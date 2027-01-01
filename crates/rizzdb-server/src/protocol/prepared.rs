//! SQL `PREPARE` / `EXECUTE` command execution and prepared-statement description cache.

use std::sync::Arc;
use std::time::Instant;

use rizzdb_core::{DataType, Error, QueryErrorKind, Result, Value};
use rizzdb_query::{
    ParsedExecute, ParsedPrepare, PreparedDescription, PreparedSql, eval_execute_params,
    resolve_prepare_param_types,
};

use super::control::{execute_control, verify_result_columns};
use super::session::{
    BoundStatement, ControlCommand, MAX_STATEMENTS_PER_CONN, PortalResult, RESULT_SHAPE_CHANGED,
    SessionState, StatementDesc, StatementKind, StoredStatement,
};
use super::simple::{
    check_described_shape, check_frame_cancel_or_timeout, execute_prepared_sql, session_statement,
};
use crate::ServerRuntime;

/// Builds parameter type hints preferring exact declared types (preserving `Decimal(p, s)` and
/// `Enum(id)`) over wire OIDs.
fn build_param_hints(prepared: &PreparedSql, declared_param_oids: &[i32]) -> Vec<Option<DataType>> {
    let declared_types = prepared.declared_param_types();
    let n = declared_param_oids.len().max(declared_types.len());
    (0..n)
        .map(|idx| {
            declared_types.get(idx).copied().flatten().or_else(|| {
                declared_param_oids
                    .get(idx)
                    .copied()
                    .filter(|&oid| oid != 0)
                    .and_then(DataType::from_pg_oid)
            })
        })
        .collect()
}

/// Stores `kind` in `state.statements` under `stmt_name` while enforcing `MAX_STATEMENTS_PER_CONN`,
/// `MAX_PREPARED_BYTES_PER_CONN`, and the per-connection session memory cap.
pub(super) fn reserve_and_store_statement(
    state: &mut SessionState,
    stmt_name: String,
    kind: StatementKind,
    approx_bytes: usize,
    is_unnamed_bypass: bool,
) -> Result<()> {
    let max_prepared = state.session_pool.max_prepared_bytes_per_conn();
    let per_conn_cap = state.session_pool.per_conn_limit();
    let old_bytes = state
        .statements
        .get(&stmt_name)
        .map_or(0, |s| s.approx_bytes);
    if !is_unnamed_bypass {
        let next_bytes = state
            .statements_bytes
            .saturating_sub(old_bytes)
            .saturating_add(approx_bytes);
        if next_bytes > max_prepared {
            return Err(Error::MemoryBudgetExceeded {
                used: next_bytes,
                budget: max_prepared,
            });
        }
        let next_conn_bytes = state
            .total_session_bytes()
            .saturating_sub(old_bytes)
            .saturating_add(approx_bytes);
        if next_conn_bytes > per_conn_cap {
            return Err(Error::MemoryBudgetExceeded {
                used: next_conn_bytes,
                budget: per_conn_cap,
            });
        }
    }
    let final_mem = if is_unnamed_bypass {
        None
    } else if let Some(prev) = state.statements.get_mut(&stmt_name) {
        if let Some(mem) = prev.stmt_mem.as_mut() {
            mem.resize(approx_bytes)?;
            prev.stmt_mem.take()
        } else {
            Some(state.session_pool.reserve(approx_bytes)?)
        }
    } else {
        Some(state.session_pool.reserve(approx_bytes)?)
    };
    state.insert_statement(
        stmt_name,
        StoredStatement {
            kind,
            approx_bytes,
            cached_desc_bytes: 0,
            stmt_mem: final_mem,
        },
    );
    Ok(())
}

/// Executes SQL `PREPARE name [(types)] AS <stmt>`, storing the statement in the unified session
/// prepared-statement map (shared with Extended Query `Parse`/`Bind`/`Execute` and `DEALLOCATE`).
pub(super) fn execute_prepare(
    state: &mut SessionState,
    parsed: &ParsedPrepare,
    deadline: Option<Instant>,
) -> Result<PortalResult> {
    check_frame_cancel_or_timeout(&state.cancel_flag, deadline, 0)?;
    if parsed.name.is_empty() {
        return Err(Error::query_error(
            QueryErrorKind::Syntax,
            "zero-length delimited identifier at or near \"\"\"\"",
        ));
    }
    if state.statements.contains_key(&parsed.name) {
        return Err(Error::query_error(
            QueryErrorKind::DuplicatePreparedStatement,
            format!("prepared statement \"{}\" already exists", parsed.name),
        ));
    }
    if state.statements.len() >= MAX_STATEMENTS_PER_CONN {
        return Err(Error::query_error(
            QueryErrorKind::Syntax,
            format!("too many prepared statements (limit {MAX_STATEMENTS_PER_CONN})"),
        ));
    }

    // Mirror Extended Query `handle_parse`: admit under global memory pressure and enforce
    // per-connection prepared-statement / session byte budgets with a transient reservation
    // BEFORE allocating the parsed AST or describing against the catalog.
    state.pressure.admit_query()?;
    let max_prepared = state.session_pool.max_prepared_bytes_per_conn();
    let per_conn_cap = state.session_pool.per_conn_limit();
    let base_approx_bytes = parsed
        .name
        .len()
        .saturating_add(parsed.body_sql.len().saturating_mul(8))
        .saturating_add(parsed.param_types.len().saturating_mul(4))
        .saturating_add(256);
    let pre_next_bytes = state.statements_bytes.saturating_add(base_approx_bytes);
    if pre_next_bytes > max_prepared {
        return Err(Error::MemoryBudgetExceeded {
            used: pre_next_bytes,
            budget: max_prepared,
        });
    }
    let pre_conn_bytes = state
        .total_session_bytes()
        .saturating_add(base_approx_bytes);
    if pre_conn_bytes > per_conn_cap {
        return Err(Error::MemoryBudgetExceeded {
            used: pre_conn_bytes,
            budget: per_conn_cap,
        });
    }
    let pre_stmt_mem = state.session_pool.reserve(base_approx_bytes)?;

    let stmt_ctx = session_statement(state, deadline);
    let prepared = rizzdb_query::prepare_sql_with(&parsed.body_sql, &stmt_ctx)?;
    if !prepared.is_preparable_sql() {
        return Err(Error::query_error(
            QueryErrorKind::Syntax,
            "utility statements cannot be prepared with PREPARE",
        ));
    }

    let (resolved_types, desc): (Vec<Option<DataType>>, PreparedDescription) =
        if let Some(tx) = state.sql.txn() {
            stmt_ctx.run(tx, || {
                let types = resolve_prepare_param_types(tx, &parsed.param_types)?;
                let desc = prepared.describe_with_param_hints(tx, &types)?;
                Ok((types, desc))
            })?
        } else {
            let ro = state.engine.begin_read_only();
            stmt_ctx.run(&ro, || {
                let types = resolve_prepare_param_types(&ro, &parsed.param_types)?;
                let desc = prepared.describe_with_param_hints(&ro, &types)?;
                Ok((types, desc))
            })?
        };
    check_frame_cancel_or_timeout(&state.cancel_flag, deadline, 0)?;

    let total_params = prepared.param_count().max(resolved_types.len());
    let mut final_types = Vec::with_capacity(total_params.min(1024));
    let mut declared_param_oids = Vec::with_capacity(total_params.min(1024));
    for idx in 0..total_params {
        let dt = resolved_types
            .get(idx)
            .copied()
            .flatten()
            .or_else(|| desc.param_types.get(idx).copied().flatten());
        final_types.push(dt);
        declared_param_oids.push(dt.map_or(0, DataType::pg_oid));
    }
    let prepared = prepared.with_declared_param_types(final_types);
    let result_shape_vec: Vec<DataType> = desc.columns.iter().flatten().map(|(_, t)| *t).collect();
    let result_shape_bytes = result_shape_vec
        .len()
        .saturating_mul(std::mem::size_of::<DataType>());
    let result_shape = Some(result_shape_vec);

    let param_bytes = total_params
        .saturating_mul(std::mem::size_of::<Option<DataType>>() + std::mem::size_of::<u32>());
    let approx_bytes = parsed
        .name
        .len()
        .saturating_add(parsed.body_sql.len().saturating_mul(8))
        .saturating_add(declared_param_oids.len().saturating_mul(4))
        .saturating_add(256)
        .max(prepared.estimated_ast_bytes())
        .saturating_add(param_bytes)
        .saturating_add(result_shape_bytes);

    drop(pre_stmt_mem);
    reserve_and_store_statement(
        state,
        parsed.name.clone(),
        StatementKind::Sql {
            prepared: Arc::new(prepared),
            declared_param_oids,
            cached_desc: None,
            result_shape,
        },
        approx_bytes,
        false,
    )?;
    Ok(PortalResult::command("PREPARE"))
}

pub(super) enum ResolvedExecute {
    Sql {
        prepared: Arc<PreparedSql>,
        params: Vec<Value>,
        expected_shape: Option<Vec<DataType>>,
    },
    Control(ControlCommand),
    Empty,
}

/// Resolves a SQL `EXECUTE name [(args)]` target, validates parameter arity & cached result shape,
/// and evaluates argument expressions against the session's active snapshot/time zone.
pub(super) fn resolve_sql_execute(
    state: &mut SessionState,
    parsed: &ParsedExecute,
    deadline: Option<Instant>,
) -> Result<ResolvedExecute> {
    let (prepared, declared_oids) = match state.statements.get(&parsed.name).map(|s| &s.kind) {
        Some(StatementKind::Sql {
            prepared,
            declared_param_oids,
            ..
        }) => (Arc::clone(prepared), declared_param_oids.clone()),
        Some(StatementKind::Control(ControlCommand::Execute(_))) => {
            return Err(Error::Unsupported {
                message: "nested EXECUTE is not supported".to_owned(),
            });
        }
        Some(StatementKind::Control(cmd)) => {
            if !parsed.args.is_empty() {
                return Err(Error::query_error(
                    QueryErrorKind::Syntax,
                    format!(
                        "wrong number of parameters for prepared statement \"{}\": expected 0, got {}",
                        parsed.name,
                        parsed.args.len()
                    ),
                ));
            }
            return Ok(ResolvedExecute::Control(cmd.clone()));
        }
        Some(StatementKind::Empty) => {
            if !parsed.args.is_empty() {
                return Err(Error::query_error(
                    QueryErrorKind::Syntax,
                    format!(
                        "wrong number of parameters for prepared statement \"{}\": expected 0, got {}",
                        parsed.name,
                        parsed.args.len()
                    ),
                ));
            }
            return Ok(ResolvedExecute::Empty);
        }
        None => {
            return Err(Error::query_error(
                QueryErrorKind::InvalidSqlStatementName,
                format!("prepared statement \"{}\" does not exist", parsed.name),
            ));
        }
    };
    let ((param_oids, cols), inferred_types) = describe_statement_with_params(state, &parsed.name)?;
    let expected = prepared.param_count().max(declared_oids.len());
    if parsed.args.len() != expected {
        return Err(Error::query_error(
            QueryErrorKind::Syntax,
            format!(
                "wrong number of parameters for prepared statement \"{}\": expected {expected}, got {}",
                parsed.name,
                parsed.args.len()
            ),
        ));
    }
    let declared_types = prepared.declared_param_types();
    let mut expected_types = Vec::with_capacity(expected.min(1024));
    for idx in 0..expected {
        let dt = declared_types
            .get(idx)
            .copied()
            .flatten()
            .or_else(|| inferred_types.get(idx).copied().flatten())
            .or_else(|| {
                param_oids
                    .get(idx)
                    .copied()
                    .filter(|&oid| oid != 0)
                    .and_then(DataType::from_pg_oid)
            })
            .unwrap_or(DataType::Text);
        expected_types.push(dt);
    }
    let stmt_ctx = session_statement(state, deadline);
    let tz = state.sql.gucs().time_zone().clone();
    let params = if parsed.args.is_empty() {
        Vec::new()
    } else if let Some(tx) = state.sql.txn() {
        stmt_ctx.run(tx, || {
            eval_execute_params(tx, &parsed.args, &expected_types, &tz)
        })?
    } else {
        let ro = state.engine.begin_read_only();
        stmt_ctx.run(&ro, || {
            eval_execute_params(&ro, &parsed.args, &expected_types, &tz)
        })?
    };
    let expected_shape = cols.map(|c| c.into_iter().map(|(_, t)| t).collect());
    Ok(ResolvedExecute::Sql {
        prepared,
        params,
        expected_shape,
    })
}

/// Executes SQL `EXECUTE name [(args)]` through the non-streaming `PortalResult` path (used when
/// `EXECUTE` runs inside an Extended Query portal or for non-SELECT / locking SELECT statements).
pub(super) fn execute_sql_prepared_control(
    state: &mut SessionState,
    runtime: &ServerRuntime,
    parsed: &ParsedExecute,
    result_formats: &[i16],
    in_multi_simple: bool,
    implicit_eligible: bool,
    deadline: Option<Instant>,
) -> Result<PortalResult> {
    match resolve_sql_execute(state, parsed, deadline)? {
        ResolvedExecute::Sql {
            prepared,
            params,
            expected_shape,
        } => {
            let res = execute_prepared_sql(
                state,
                &prepared,
                &params,
                result_formats,
                implicit_eligible,
                in_multi_simple,
                deadline,
            )?;
            if let PortalResult::Rows { rs, .. } = &res {
                check_described_shape(expected_shape.as_deref(), rs.columns())?;
            }
            Ok(res)
        }
        ResolvedExecute::Control(inner_cmd) => execute_control(
            state,
            runtime,
            &inner_cmd,
            result_formats,
            in_multi_simple,
            implicit_eligible,
            deadline,
        ),
        ResolvedExecute::Empty => Ok(PortalResult::Empty),
    }
}

pub(super) fn describe_statement_cached(
    state: &mut SessionState,
    stmt_name: &str,
) -> Result<StatementDesc> {
    Ok(describe_statement_with_params(state, stmt_name)?.0)
}

pub(super) fn describe_bound_statement(
    state: &SessionState,
    bound: &BoundStatement,
) -> Result<Option<Vec<(String, DataType)>>> {
    match bound {
        BoundStatement::Empty => Ok(None),
        BoundStatement::Control(ControlCommand::Show(what)) => {
            Ok(Some(vec![(what.to_ascii_lowercase(), DataType::Text)]))
        }
        BoundStatement::Control(ControlCommand::ShowAll) => Ok(Some(vec![
            ("name".to_owned(), DataType::Text),
            ("setting".to_owned(), DataType::Text),
            ("description".to_owned(), DataType::Text),
        ])),
        BoundStatement::Control(ControlCommand::Backup(_)) => Ok(Some(vec![
            ("backup_ts".to_owned(), DataType::Int64),
            ("files".to_owned(), DataType::Int64),
            ("wal_segments".to_owned(), DataType::Int64),
            ("copied_bytes".to_owned(), DataType::Int64),
        ])),
        BoundStatement::Control(ControlCommand::Verify) => Ok(Some(verify_result_columns())),
        BoundStatement::Control(ControlCommand::Execute(exec)) => {
            let Some(target) = state.statements.get(&exec.name) else {
                return Err(Error::query_error(
                    QueryErrorKind::InvalidSqlStatementName,
                    format!("prepared statement \"{}\" does not exist", exec.name),
                ));
            };
            // Nested or cyclic `EXECUTE` yields `NoData` (matches PG 19) and never recurses.
            if matches!(
                target.kind,
                StatementKind::Control(ControlCommand::Execute(_))
            ) {
                return Ok(None);
            }
            let target_bound = BoundStatement::from_kind(&target.kind);
            describe_bound_statement(state, &target_bound)
        }
        BoundStatement::Control(_) => Ok(None),
        BoundStatement::Sql {
            prepared,
            declared_param_oids,
        } => {
            let pre_desc_bytes = prepared
                .param_count()
                .max(declared_param_oids.len())
                .saturating_mul(std::mem::size_of::<Option<DataType>>().saturating_mul(2));
            let _pre_desc_mem = match &state.query_pool {
                Some(pool) if pre_desc_bytes > 0 => Some(pool.reserve(pre_desc_bytes)?),
                _ => None,
            };
            let param_hints = build_param_hints(prepared, declared_param_oids);
            let deadline = crate::clock::opt_deadline(state.effective_statement_timeout());
            let stmt_ctx = session_statement(state, deadline);
            let desc = if let Some(tx) = state.sql.txn() {
                stmt_ctx.run(tx, || prepared.describe_with_param_hints(tx, &param_hints))?
            } else {
                let ro = state.engine.begin_read_only();
                stmt_ctx.run(&ro, || {
                    prepared.describe_with_param_hints(&ro, &param_hints)
                })?
            };
            Ok(desc.columns)
        }
    }
}

pub(super) fn describe_statement_with_params(
    state: &mut SessionState,
    stmt_name: &str,
) -> Result<(StatementDesc, Vec<Option<DataType>>)> {
    let staged_ddl = state.sql.txn().is_some_and(|tx| tx.has_staged_ddl());
    if let Some(stmt) = state.statements.get(stmt_name) {
        match &stmt.kind {
            StatementKind::Empty => return Ok(((Vec::new(), None), Vec::new())),
            StatementKind::Control(ControlCommand::Show(what)) => {
                return Ok((
                    (
                        Vec::new(),
                        Some(vec![(what.to_ascii_lowercase(), DataType::Text)]),
                    ),
                    Vec::new(),
                ));
            }
            StatementKind::Control(ControlCommand::ShowAll) => {
                return Ok((
                    (
                        Vec::new(),
                        Some(vec![
                            ("name".to_owned(), DataType::Text),
                            ("setting".to_owned(), DataType::Text),
                            ("description".to_owned(), DataType::Text),
                        ]),
                    ),
                    Vec::new(),
                ));
            }
            StatementKind::Control(ControlCommand::Backup(_)) => {
                return Ok((
                    (
                        Vec::new(),
                        Some(vec![
                            ("backup_ts".to_owned(), DataType::Int64),
                            ("files".to_owned(), DataType::Int64),
                            ("wal_segments".to_owned(), DataType::Int64),
                            ("copied_bytes".to_owned(), DataType::Int64),
                        ]),
                    ),
                    Vec::new(),
                ));
            }
            StatementKind::Control(ControlCommand::Verify) => {
                return Ok(((Vec::new(), Some(verify_result_columns())), Vec::new()));
            }
            StatementKind::Control(ControlCommand::Execute(exec)) => {
                let target_name = exec.name.clone();
                // Nested or cyclic `EXECUTE` yields `NoData` (matches PG 19) and never recurses.
                if matches!(
                    state.statements.get(&target_name).map(|s| &s.kind),
                    Some(StatementKind::Control(ControlCommand::Execute(_)))
                ) {
                    return Ok(((Vec::new(), None), Vec::new()));
                }
                let ((_, cols), _) = describe_statement_with_params(state, &target_name)?;
                return Ok(((Vec::new(), cols), Vec::new()));
            }
            StatementKind::Control(_) => return Ok(((Vec::new(), None), Vec::new())),
            StatementKind::Sql {
                cached_desc: Some((env, param_types, desc)),
                ..
            } if !staged_ddl && *env == state.current_bind_env() => {
                return Ok((desc.clone(), param_types.clone()));
            }
            StatementKind::Sql { .. } => {}
        }
    } else {
        return Err(Error::InvalidQuery {
            kind: QueryErrorKind::InvalidSqlStatementName,
            message: format!("prepared statement {stmt_name:?} does not exist"),
        });
    }

    let (prepared, declared_param_oids) = match &state.statements[stmt_name].kind {
        StatementKind::Sql {
            prepared,
            declared_param_oids,
            ..
        } => (Arc::clone(prepared), declared_param_oids.clone()),
        _ => unreachable!("handled above"),
    };

    let pre_desc_bytes = prepared
        .param_count()
        .max(declared_param_oids.len())
        .saturating_mul(
            std::mem::size_of::<Option<DataType>>()
                .saturating_mul(2)
                .saturating_add(std::mem::size_of::<u32>()),
        );
    let _pre_desc_mem = match &state.query_pool {
        Some(pool) if pre_desc_bytes > 0 => Some(pool.reserve(pre_desc_bytes)?),
        _ => None,
    };

    let param_hints = build_param_hints(&prepared, &declared_param_oids);
    let deadline = crate::clock::opt_deadline(state.effective_statement_timeout());
    check_frame_cancel_or_timeout(&state.cancel_flag, deadline, 0)?;
    let stmt_ctx = session_statement(state, deadline);
    let (desc, described_cat_ver): (PreparedDescription, rizzdb_core::CatalogVersion) =
        if let Some(tx) = state.sql.txn() {
            let ver = tx.snapshot().catalog_version;
            let d = stmt_ctx.run(tx, || prepared.describe_with_param_hints(tx, &param_hints))?;
            (d, ver)
        } else {
            let ro = state.engine.begin_read_only();
            let ver = ro.snapshot().catalog_version;
            let d = stmt_ctx.run(&ro, || {
                prepared.describe_with_param_hints(&ro, &param_hints)
            })?;
            (d, ver)
        };
    check_frame_cancel_or_timeout(&state.cancel_flag, deadline, 0)?;
    let n = desc.param_types.len().max(declared_param_oids.len());
    let mut oids = Vec::with_capacity(n);
    for idx in 0..n {
        let decl = declared_param_oids.get(idx).copied().unwrap_or(0);
        let oid = if decl != 0 {
            decl
        } else {
            desc.param_types
                .get(idx)
                .copied()
                .flatten()
                .map_or(25, DataType::pg_oid)
        };
        oids.push(oid);
    }
    let result: StatementDesc = (oids, desc.columns);
    let shape: Vec<DataType> = result.1.iter().flatten().map(|(_, t)| *t).collect();
    record_statement_result_shape(state, stmt_name, None, shape)?;
    let cur_env = state.bind_env_at(described_cat_ver);
    let col_bytes: usize = result.1.as_ref().map_or(0, |cols| {
        cols.iter()
            .map(|(name, _)| {
                name.len()
                    .saturating_add(std::mem::size_of::<(String, DataType)>())
            })
            .sum()
    });
    let desc_bytes = result
        .0
        .len()
        .saturating_mul(std::mem::size_of::<u32>())
        .saturating_add(
            desc.param_types
                .len()
                .saturating_mul(std::mem::size_of::<Option<DataType>>()),
        )
        .saturating_add(col_bytes)
        .saturating_add(cur_env.approx_bytes());
    let _post_desc_mem = match &state.query_pool {
        Some(pool) if desc_bytes > pre_desc_bytes => {
            Some(pool.reserve(desc_bytes - pre_desc_bytes)?)
        }
        _ => None,
    };
    drop(_post_desc_mem);
    drop(_pre_desc_mem);

    if !staged_ddl && state.statements.contains_key(stmt_name) {
        let max_prepared = state.session_pool.max_prepared_bytes_per_conn();
        let per_conn_cap = state.session_pool.per_conn_limit();
        let cur_total_conn = state.total_session_bytes();
        if let Some(stmt) = state.statements.get_mut(stmt_name) {
            let base_bytes = stmt.approx_bytes.saturating_sub(stmt.cached_desc_bytes);
            let new_stmt_bytes = base_bytes.saturating_add(desc_bytes);
            let next_total = state
                .statements_bytes
                .saturating_sub(stmt.cached_desc_bytes)
                .saturating_add(desc_bytes);
            let next_conn_total = cur_total_conn
                .saturating_sub(stmt.cached_desc_bytes)
                .saturating_add(desc_bytes);
            if let StatementKind::Sql { cached_desc, .. } = &mut stmt.kind {
                let can_cache = next_total <= max_prepared
                    && next_conn_total <= per_conn_cap
                    && stmt
                        .stmt_mem
                        .as_mut()
                        .is_none_or(|mem| mem.resize(new_stmt_bytes).is_ok());
                if can_cache {
                    *cached_desc = Some((cur_env, desc.param_types.clone(), result.clone()));
                    stmt.approx_bytes = new_stmt_bytes;
                    stmt.cached_desc_bytes = desc_bytes;
                    state.statements_bytes = next_total;
                } else if stmt.cached_desc_bytes > 0 {
                    *cached_desc = None;
                    stmt.approx_bytes = base_bytes;
                    state.statements_bytes = state
                        .statements_bytes
                        .saturating_sub(stmt.cached_desc_bytes);
                    stmt.cached_desc_bytes = 0;
                    if let Some(mem) = stmt.stmt_mem.as_mut() {
                        let _ = mem.resize(base_bytes);
                    }
                }
            }
        }
    }
    Ok((result, desc.param_types))
}

/// Validates or records `shape` as the first described result shape of `stmt_name`, charging its
/// retained `Vec<DataType>` bytes against `SessionMemoryPool` when first populated.
///
/// When `expected_prepared` is `Some(p)`, the update is skipped if `stmt_name` was replaced or
/// closed since the portal was bound (preserving detached portal semantics).
pub(super) fn record_statement_result_shape(
    state: &mut SessionState,
    stmt_name: &str,
    expected_prepared: Option<&Arc<PreparedSql>>,
    shape: Vec<DataType>,
) -> Result<()> {
    let max_prepared = state.session_pool.max_prepared_bytes_per_conn();
    let per_conn_cap = state.session_pool.per_conn_limit();
    let cur_total_conn = state.total_session_bytes();
    let Some(stmt) = state.statements.get_mut(stmt_name) else {
        return Ok(());
    };
    let StatementKind::Sql {
        prepared,
        result_shape,
        ..
    } = &mut stmt.kind
    else {
        return Ok(());
    };
    if let Some(expected) = expected_prepared
        && !Arc::ptr_eq(prepared, expected)
    {
        return Ok(());
    }
    match result_shape {
        Some(first)
            if !first
                .iter()
                .copied()
                .map(DataType::pg_oid)
                .eq(shape.iter().copied().map(DataType::pg_oid)) =>
        {
            Err(Error::Unsupported {
                message: RESULT_SHAPE_CHANGED.to_owned(),
            })
        }
        Some(_) => Ok(()),
        None => {
            let shape_bytes = shape.len().saturating_mul(std::mem::size_of::<DataType>());
            if shape_bytes > 0 && stmt.stmt_mem.is_some() {
                let next_stmt_bytes = stmt.approx_bytes.saturating_add(shape_bytes);
                let next_stmts_total = state.statements_bytes.saturating_add(shape_bytes);
                if next_stmts_total > max_prepared {
                    return Err(Error::MemoryBudgetExceeded {
                        used: next_stmts_total,
                        budget: max_prepared,
                    });
                }
                let next_conn_total = cur_total_conn.saturating_add(shape_bytes);
                if next_conn_total > per_conn_cap {
                    return Err(Error::MemoryBudgetExceeded {
                        used: next_conn_total,
                        budget: per_conn_cap,
                    });
                }
                if let Some(mem) = stmt.stmt_mem.as_mut() {
                    mem.resize(next_stmt_bytes)?;
                }
                stmt.approx_bytes = next_stmt_bytes;
                state.statements_bytes = next_stmts_total;
            }
            *result_shape = Some(shape);
            Ok(())
        }
    }
}
