//! PostgreSQL Extended Query protocol (`Parse`/`Bind`/`Describe`/`Execute`/`Close`) (`ADR-0110`).

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use rizzdb_core::{DataType, Error, Result};
use rizzdb_query::{PreparedDescription, estimate_result_set_bytes, strip_leading_sql_comments};

use super::control::{execute_control, parse_control_command, verify_result_columns};
use super::session::{
    BoundStatement, ControlCommand, MAX_PORTALS_PER_CONN, MAX_STATEMENTS_PER_CONN, PortalResult,
    RESULT_SHAPE_CHANGED, SessionState, StatementDesc, StatementKind, StoredPortal,
    StoredStatement,
};
use super::simple::{
    CancelFlagGuard, check_described_shape, check_frame_cancel_or_timeout, check_not_aborted,
    execute_prepared_sql, resolve_result_formats, run_copy_from_stdin, session_statement,
    stream_prepared_select,
};
use crate::wire::{
    ClientStream, decode_param, format_wire_tag, read_cstr, read_i16, read_i32,
    write_command_complete, write_empty_query, write_no_data, write_notice,
    write_param_description, write_param_status, write_portal_suspended, write_row_description,
    write_row_view,
};
use crate::{ServerRuntime, SessionPoolSlot};

fn read_cstr_slice<'a>(body: &'a [u8], off: &mut usize) -> Result<&'a str> {
    let rest = body.get(*off..).ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: "truncated message".to_owned(),
    })?;
    let nul = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "unterminated string in wire message".to_owned(),
        })?;
    let s = std::str::from_utf8(&rest[..nul]).map_err(|_| Error::InvalidEncoding {
        message: "invalid UTF-8 in wire message".to_owned(),
    })?;
    *off += nul + 1;
    Ok(s)
}

pub(super) fn handle_parse(
    state: &mut SessionState,
    body_buf: rizzdb_core::TrackedBuf,
    frame_slot: Option<SessionPoolSlot>,
) -> Result<()> {
    let deadline = crate::clock::opt_deadline(state.effective_statement_timeout());
    check_frame_cancel_or_timeout(&state.cancel_flag, deadline, 0)?;

    let max_prepared = state.session_pool.max_prepared_bytes_per_conn();
    let per_conn_cap = state.session_pool.per_conn_limit();

    // Parse slices directly on `body_buf` and validate session limits BEFORE allocating owned
    // copies of large query strings so oversized Parse frames cannot double memory before rejection.
    let (stmt_name, query, declared_param_oids, is_unnamed_bypass, base_approx_bytes, old_bytes) = {
        let body = body_buf.as_slice();
        let mut off = 0;
        let stmt_name_s = read_cstr_slice(body, &mut off)?;
        let query_s = read_cstr_slice(body, &mut off)?;
        let num_oids =
            usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "negative parameter OID count in Parse".to_owned(),
            })?;
        let trimmed_s = query_s.trim().trim_end_matches(';').trim();
        if state.sql.is_aborted() {
            let allowed_end = matches!(
                parse_control_command(trimmed_s),
                Ok(Some(ref cmd)) if cmd.is_txn_end()
            );
            check_not_aborted(state, allowed_end)?;
        }
        if !stmt_name_s.is_empty() && state.statements.contains_key(stmt_name_s) {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::DuplicatePreparedStatement,
                message: format!("prepared statement \"{stmt_name_s}\" already exists"),
            });
        }
        if !stmt_name_s.is_empty() && state.statements.len() >= MAX_STATEMENTS_PER_CONN {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("too many prepared statements (limit {MAX_STATEMENTS_PER_CONN})"),
            });
        }
        let stripped_s = strip_leading_sql_comments(trimmed_s);
        let is_unnamed_bypass = stmt_name_s.is_empty()
            && !stripped_s.is_empty()
            && matches!(
                parse_control_command(stripped_s),
                Ok(Some(ref cmd)) if cmd.bypasses_memory_pressure()
            );
        let old_bytes = state
            .statements
            .get(stmt_name_s)
            .map_or(0, |s| s.approx_bytes);
        let base_approx_bytes = if is_unnamed_bypass {
            0
        } else {
            stmt_name_s
                .len()
                .saturating_add(trimmed_s.len().saturating_mul(8))
                .saturating_add(num_oids.saturating_mul(4))
                .saturating_add(256)
        };
        if !is_unnamed_bypass {
            let pre_next_bytes = state
                .statements_bytes
                .saturating_sub(old_bytes)
                .saturating_add(base_approx_bytes);
            if pre_next_bytes > max_prepared {
                return Err(Error::MemoryBudgetExceeded {
                    used: pre_next_bytes,
                    budget: max_prepared,
                });
            }
            let pre_conn_bytes = state
                .total_session_bytes()
                .saturating_sub(old_bytes)
                .saturating_add(base_approx_bytes);
            if pre_conn_bytes > per_conn_cap {
                return Err(Error::MemoryBudgetExceeded {
                    used: pre_conn_bytes,
                    budget: per_conn_cap,
                });
            }
        }
        let mut declared_param_oids =
            Vec::with_capacity(num_oids.min(body.len().saturating_sub(off) / 4));
        for _ in 0..num_oids {
            declared_param_oids.push(read_i32(body, &mut off)?);
        }
        (
            stmt_name_s.to_owned(),
            trimmed_s.to_owned(),
            declared_param_oids,
            is_unnamed_bypass,
            base_approx_bytes,
            old_bytes,
        )
    };
    // Release the wire-frame reservation before reserving `StoredStatement` memory so large Parse
    // messages never double-charge `SessionMemoryPool` / `QueryMemoryPool`, then reserve
    // `base_approx_bytes` BEFORE calling `prepare_sql_with` so concurrent connections cannot
    // bypass the global session cap during AST construction.
    drop(body_buf);
    drop(frame_slot);

    let trimmed = query.trim().trim_end_matches(';').trim();
    let stripped = strip_leading_sql_comments(trimmed);
    let parsed_control = if stripped.is_empty() {
        None
    } else {
        parse_control_command(stripped)?
    };

    let mut stmt_mem = if is_unnamed_bypass {
        None
    } else if base_approx_bytes > old_bytes {
        Some(state.session_pool.reserve(base_approx_bytes - old_bytes)?)
    } else {
        None
    };

    let mut approx_bytes = base_approx_bytes;
    let kind = if stripped.is_empty() {
        StatementKind::Empty
    } else if let Some(cmd) = parsed_control {
        if !cmd.bypasses_memory_pressure() {
            state.pressure.admit_query()?;
        }
        StatementKind::Control(cmd)
    } else {
        state.pressure.admit_query()?;
        let prepared =
            rizzdb_query::prepare_sql_with(trimmed, &session_statement(state, deadline))?;
        let param_bytes = prepared
            .param_count()
            .saturating_mul(std::mem::size_of::<Option<DataType>>() + std::mem::size_of::<u32>());
        approx_bytes = approx_bytes
            .max(prepared.estimated_ast_bytes())
            .saturating_add(param_bytes);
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
        StatementKind::Sql {
            prepared: Arc::new(prepared),
            declared_param_oids,
            cached_desc: None,
            result_shape: None,
        }
    };

    // Release the temporary delta guard before finalizing the statement's full reservation
    // (updating any replaced statement in place without double-charging).
    drop(stmt_mem.take());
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

fn describe_statement_cached(state: &mut SessionState, stmt_name: &str) -> Result<StatementDesc> {
    Ok(describe_statement_with_params(state, stmt_name)?.0)
}

fn describe_bound_statement(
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
            let param_hints: Vec<Option<DataType>> = declared_param_oids
                .iter()
                .map(|&oid| {
                    if oid == 0 {
                        None
                    } else {
                        DataType::from_pg_oid(oid)
                    }
                })
                .collect();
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

fn describe_statement_with_params(
    state: &mut SessionState,
    stmt_name: &str,
) -> Result<(StatementDesc, Vec<Option<DataType>>)> {
    let staged_ddl = state.sql.txn().is_some_and(|tx| tx.has_staged_ddl());
    let cat_ver = state.current_catalog_version();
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
            StatementKind::Control(_) => return Ok(((Vec::new(), None), Vec::new())),
            StatementKind::Sql {
                cached_desc: Some((v, sp, param_types, desc)),
                ..
            } if !staged_ddl && *v == cat_ver && sp == state.sql.gucs().search_path() => {
                return Ok((desc.clone(), param_types.clone()));
            }
            StatementKind::Sql { .. } => {}
        }
    } else {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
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

    let param_hints: Vec<Option<DataType>> = declared_param_oids
        .iter()
        .map(|&oid| {
            if oid == 0 {
                None
            } else {
                DataType::from_pg_oid(oid)
            }
        })
        .collect();
    let deadline = crate::clock::opt_deadline(state.effective_statement_timeout());
    check_frame_cancel_or_timeout(&state.cancel_flag, deadline, 0)?;
    let stmt_ctx = session_statement(state, deadline);
    let desc: PreparedDescription = if let Some(tx) = state.sql.txn() {
        stmt_ctx.run(tx, || prepared.describe_with_param_hints(tx, &param_hints))?
    } else {
        let ro = state.engine.begin_read_only();
        stmt_ctx.run(&ro, || {
            prepared.describe_with_param_hints(&ro, &param_hints)
        })?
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
    if let Some(StoredStatement {
        kind: StatementKind::Sql { result_shape, .. },
        ..
    }) = state.statements.get_mut(stmt_name)
    {
        let shape: Vec<DataType> = result.1.iter().flatten().map(|(_, t)| *t).collect();
        match result_shape {
            Some(first) if *first != shape => {
                return Err(Error::Unsupported {
                    message: RESULT_SHAPE_CHANGED.to_owned(),
                });
            }
            Some(_) => {}
            None => *result_shape = Some(shape),
        }
    }
    let cur_search_path = state.sql.gucs().search_path().to_owned();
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
        .saturating_add(cur_search_path.len());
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
                    *cached_desc = Some((
                        cat_ver,
                        cur_search_path,
                        desc.param_types.clone(),
                        result.clone(),
                    ));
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

pub(super) fn handle_bind(
    state: &mut SessionState,
    body_buf: rizzdb_core::TrackedBuf,
    frame_slot: Option<SessionPoolSlot>,
) -> Result<()> {
    let body = body_buf.as_slice();
    let mut off = 0;
    let portal_name = read_cstr(body, &mut off)?;
    let stmt_name = read_cstr(body, &mut off)?;

    // Enforce 25P02 across Bind (allowing only ROLLBACK/COMMIT statements).
    if state.sql.is_aborted() {
        let allowed_end = state
            .statements
            .get(&stmt_name)
            .is_some_and(|s| s.kind.is_txn_end());
        check_not_aborted(state, allowed_end)?;
    }

    let num_param_fmts =
        usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "negative param format count in Bind".to_owned(),
        })?;
    let mut param_fmts = Vec::with_capacity(num_param_fmts.min(body.len().saturating_sub(off) / 2));
    for _ in 0..num_param_fmts {
        param_fmts.push(read_i16(body, &mut off)?);
    }

    let num_params =
        usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "negative param count in Bind".to_owned(),
        })?;
    let mut raw_params: Vec<Option<&[u8]>> =
        Vec::with_capacity(num_params.min(body.len().saturating_sub(off) / 4));
    for _ in 0..num_params {
        let len = read_i32(body, &mut off)?;
        if len < 0 {
            raw_params.push(None);
        } else {
            let len = len as usize;
            let end = off.checked_add(len).ok_or_else(|| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "truncated parameter bytes in Bind".to_owned(),
            })?;
            let slice = body.get(off..end).ok_or_else(|| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "truncated parameter bytes in Bind".to_owned(),
            })?;
            off = end;
            raw_params.push(Some(slice));
        }
    }

    for &fmt in &param_fmts {
        if fmt != 0 && fmt != 1 {
            return Err(Error::InvalidParameterValue {
                message: format!("unsupported format code: {fmt}"),
            });
        }
    }
    if num_param_fmts > 1 && num_param_fmts != num_params {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::ProtocolViolation,
            message: format!(
                "bind message has {num_param_fmts} parameter formats but {num_params} parameters"
            ),
        });
    }

    let num_result_fmts =
        usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "negative result format count in Bind".to_owned(),
        })?;
    let mut result_formats =
        Vec::with_capacity(num_result_fmts.min(body.len().saturating_sub(off) / 2));
    for _ in 0..num_result_fmts {
        let fmt = read_i16(body, &mut off)?;
        if fmt != 0 && fmt != 1 {
            return Err(Error::InvalidParameterValue {
                message: format!("unsupported format code: {fmt}"),
            });
        }
        result_formats.push(fmt);
    }

    if !portal_name.is_empty() && state.portals.contains_key(&portal_name) {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::DuplicateCursor,
            message: format!("cursor \"{portal_name}\" already exists"),
        });
    }

    if !portal_name.is_empty() && state.portals.len() >= MAX_PORTALS_PER_CONN {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("too many open portals (limit {MAX_PORTALS_PER_CONN})"),
        });
    }

    if !state.statements.contains_key(&stmt_name) {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("prepared statement {stmt_name:?} does not exist"),
        });
    }

    let (expected_params, is_bypass_control, is_empty_stmt) =
        match &state.statements[&stmt_name].kind {
            StatementKind::Sql { prepared, .. } => (prepared.param_count(), false, false),
            StatementKind::Control(cmd) => (0, cmd.bypasses_memory_pressure(), false),
            StatementKind::Empty => (0, false, true),
        };
    if !is_bypass_control && !is_empty_stmt {
        state.pressure.admit_query()?;
    }
    if num_params != expected_params {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::ProtocolViolation,
            message: format!(
                "bind message supplies {num_params} parameters, but prepared statement \"{stmt_name}\" requires {expected_params}"
            ),
        });
    }

    if num_result_fmts > 1 {
        let bound_preview = BoundStatement::from_kind(&state.statements[&stmt_name].kind);
        let ncols = describe_bound_statement(state, &bound_preview)?.map_or(0, |cols| cols.len());
        if num_result_fmts != ncols {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::ProtocolViolation,
                message: format!(
                    "bind message has {num_result_fmts} result formats but query has {ncols} columns"
                ),
            });
        }
    }

    // A described statement whose catalog or search_path changed is described again: a result
    // that differs from its first description fails the Bind.
    {
        let staged_ddl = state.sql.txn().is_some_and(|tx| tx.has_staged_ddl());
        let cat_ver = state.current_catalog_version();
        let cur_search_path = state.sql.gucs().search_path();
        let stale = matches!(
            state.statements.get(&stmt_name),
            Some(StoredStatement {
                kind: StatementKind::Sql {
                    cached_desc,
                    result_shape: Some(_),
                    ..
                },
                ..
            }) if staged_ddl
                || !matches!(cached_desc, Some((v, sp, _, _)) if *v == cat_ver && sp == cur_search_path)
        );
        if stale
            && let Err(Error::Unsupported { message }) =
                describe_statement_with_params(state, &stmt_name)
            && message == RESULT_SHAPE_CHANGED
        {
            return Err(Error::Unsupported { message });
        }
    }

    let is_unnamed_bypass_portal = is_bypass_control && portal_name.is_empty();
    let max_portal_params = state.session_pool.max_portal_params_bytes_per_conn();
    let per_conn_cap = state.session_pool.per_conn_limit();
    let existing_params_bytes: usize = state
        .portals
        .iter()
        .filter(|(k, _)| k.as_str() != portal_name.as_str())
        .map(|(_, p)| p.params_bytes)
        .sum();
    let replaced_portal_bytes = state
        .portals
        .get(&portal_name)
        .map_or(0, |p| p.params_bytes.saturating_add(p.result_bytes));
    let stmt_bytes = state.statements[&stmt_name].approx_bytes;
    let fixed_portal_overhead = stmt_bytes
        .saturating_add(portal_name.len())
        .saturating_add(stmt_name.len())
        .saturating_add(result_formats.len() * std::mem::size_of::<i16>());
    if !is_unnamed_bypass_portal {
        let raw_param_sum: usize = raw_params.iter().filter_map(|p| p.map(|s| s.len())).sum();
        let pre_portal_bytes = raw_param_sum.saturating_add(fixed_portal_overhead);
        let pre_total_params = existing_params_bytes.saturating_add(pre_portal_bytes);
        if pre_total_params > max_portal_params {
            return Err(Error::MemoryBudgetExceeded {
                used: pre_total_params,
                budget: max_portal_params,
            });
        }
        let pre_total_conn = state
            .total_session_bytes()
            .saturating_sub(replaced_portal_bytes)
            .saturating_add(pre_portal_bytes);
        if pre_total_conn > per_conn_cap {
            return Err(Error::MemoryBudgetExceeded {
                used: pre_total_conn,
                budget: per_conn_cap,
            });
        }
    }

    let mut params = Vec::with_capacity(raw_params.len());
    let mut decoded_params_bytes = 0usize;
    if !raw_params.is_empty() {
        let staged_ddl = state.sql.txn().is_some_and(|tx| tx.has_staged_ddl());
        let cat_ver = state.current_catalog_version();
        let cur_search_path = state.sql.gucs().search_path();
        let need_describe = staged_ddl
            || matches!(
                state.statements.get(&stmt_name),
                Some(StoredStatement {
                    kind: StatementKind::Sql { cached_desc, .. },
                    ..
                }) if !matches!(cached_desc, Some((v, sp, _, _)) if *v == cat_ver && sp == cur_search_path)
            );
        let fresh_inferred: Option<Vec<Option<DataType>>> = if need_describe {
            match describe_statement_with_params(state, &stmt_name) {
                Ok((_, p)) => Some(p),
                Err(Error::Unsupported { message }) if message == RESULT_SHAPE_CHANGED => {
                    return Err(Error::Unsupported { message });
                }
                Err(err @ (Error::MemoryBudgetExceeded { .. } | Error::QueryCancelled { .. })) => {
                    return Err(err);
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let cur_search_path = state.sql.gucs().search_path();
        let (declared_oids, inferred_types): (&[i32], &[Option<DataType>]) =
            match &state.statements[&stmt_name].kind {
                StatementKind::Sql {
                    declared_param_oids,
                    cached_desc: Some((v, sp, param_types, _)),
                    ..
                } if !staged_ddl && *v == cat_ver && sp == cur_search_path => {
                    (declared_param_oids.as_slice(), param_types.as_slice())
                }
                StatementKind::Sql {
                    declared_param_oids,
                    ..
                } => (
                    declared_param_oids.as_slice(),
                    fresh_inferred.as_deref().unwrap_or(&[]),
                ),
                _ => (&[], &[]),
            };
        let bind_enums =
            crate::wire::EnumSnapshot::from_txn_or_engine(state.sql.txn(), &state.engine);
        for (idx, raw) in raw_params.iter().enumerate() {
            let fmt = match param_fmts.as_slice() {
                [] => 0,
                [single] => *single,
                many => many.get(idx).copied().unwrap_or(0),
            };
            let oid = declared_oids.get(idx).copied().unwrap_or(0);
            let inferred = inferred_types.get(idx).copied().flatten();
            let val = decode_param(
                *raw,
                fmt,
                oid,
                inferred,
                state.sql.gucs().time_zone(),
                &|id| bind_enums.get(id),
            )?;
            if !is_unnamed_bypass_portal {
                decoded_params_bytes =
                    decoded_params_bytes.saturating_add(crate::copy::estimate_value_bytes(&val));
                let cur_portal_bytes = decoded_params_bytes.saturating_add(fixed_portal_overhead);
                let cur_total_params = existing_params_bytes.saturating_add(cur_portal_bytes);
                if cur_total_params > max_portal_params {
                    return Err(Error::MemoryBudgetExceeded {
                        used: cur_total_params,
                        budget: max_portal_params,
                    });
                }
                let cur_total_conn = state
                    .total_session_bytes()
                    .saturating_sub(replaced_portal_bytes)
                    .saturating_add(cur_portal_bytes);
                if cur_total_conn > per_conn_cap {
                    return Err(Error::MemoryBudgetExceeded {
                        used: cur_total_conn,
                        budget: per_conn_cap,
                    });
                }
            }
            params.push(val);
        }
    }

    let stored_stmt = &state.statements[&stmt_name];
    let bound_stmt = BoundStatement::from_kind(&stored_stmt.kind);
    let described = match &stored_stmt.kind {
        StatementKind::Sql { result_shape, .. } => result_shape.clone(),
        _ => None,
    };
    let params_bytes: usize = if is_unnamed_bypass_portal {
        0
    } else {
        decoded_params_bytes.saturating_add(fixed_portal_overhead)
    };
    if !is_unnamed_bypass_portal {
        let total_params_bytes = existing_params_bytes.saturating_add(params_bytes);
        if total_params_bytes > max_portal_params {
            return Err(Error::MemoryBudgetExceeded {
                used: total_params_bytes,
                budget: max_portal_params,
            });
        }
        let total_conn_bytes = state
            .total_session_bytes()
            .saturating_sub(replaced_portal_bytes)
            .saturating_add(params_bytes);
        if total_conn_bytes > per_conn_cap {
            return Err(Error::MemoryBudgetExceeded {
                used: total_conn_bytes,
                budget: per_conn_cap,
            });
        }
    }
    // Drop any previous portal with the same name and free the incoming wire-frame `TrackedBuf`
    // and its `SessionPoolSlot` before reserving for the replacement so Bind never double-charges
    // either pool (`ADR-0111`).
    state.portals.remove(&portal_name);
    drop(body_buf);
    drop(frame_slot);
    let param_mem = if params_bytes > 0 {
        Some(state.session_pool.reserve(params_bytes)?)
    } else {
        None
    };

    state.portals.insert(
        portal_name,
        StoredPortal {
            bound_stmt,
            params: Arc::from(params),
            params_bytes,
            result_bytes: 0,
            result_formats,
            executed: None,
            described,
            _param_mem: param_mem,
        },
    );
    Ok(())
}

pub(super) fn handle_describe(
    stream: &mut ClientStream,
    state: &mut SessionState,
    body: &[u8],
) -> Result<()> {
    let kind = *body.first().ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: "empty Describe message".to_owned(),
    })?;
    let mut off = 1;
    let name = read_cstr(body, &mut off)?;
    match kind {
        b'S' => {
            if state.sql.is_aborted() {
                let allowed_end = state
                    .statements
                    .get(&name)
                    .is_some_and(|s| s.kind.is_txn_end());
                check_not_aborted(state, allowed_end)?;
            }
            let (param_oids, columns) = describe_statement_cached(state, &name)?;
            write_param_description(stream, &param_oids)
                .map_err(|e| crate::io_err("pgwire_write", e))?;
            match columns {
                Some(cols) => {
                    let text_fmts = vec![0i16; cols.len()];
                    write_row_description(stream, &cols, &text_fmts)
                        .map_err(|e| crate::io_err("pgwire_write", e))?;
                }
                None => write_no_data(stream).map_err(|e| crate::io_err("pgwire_write", e))?,
            }
            Ok(())
        }
        b'P' => {
            let (bound_stmt, result_formats) = state
                .portals
                .get(&name)
                .map(|p| (p.bound_stmt.clone(), p.result_formats.clone()))
                .ok_or_else(|| {
                    if state.sql.is_aborted() {
                        Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::InFailedSqlTransaction,
                            message: "current transaction is aborted, commands ignored until end of transaction block".to_owned(),
                        }
                    } else {
                        Error::InvalidQuery { kind: rizzdb_core::QueryErrorKind::Syntax, message: format!("portal {name:?} does not exist"),
                        }
                    }
                })?;
            if state.sql.is_aborted() {
                check_not_aborted(state, bound_stmt.is_txn_end())?;
            }
            let columns = describe_bound_statement(state, &bound_stmt)?;
            if let Some(p) = state.portals.get_mut(&name) {
                p.described = columns
                    .as_ref()
                    .map(|cols| cols.iter().map(|(_, t)| *t).collect());
            }
            match columns {
                Some(cols) => {
                    let fmts = resolve_result_formats(&cols, &result_formats);
                    write_row_description(stream, &cols, &fmts)
                        .map_err(|e| crate::io_err("pgwire_write", e))?;
                }
                None => write_no_data(stream).map_err(|e| crate::io_err("pgwire_write", e))?,
            }
            Ok(())
        }
        other => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("invalid Describe target {}", format_wire_tag(other)),
        }),
    }
}

fn try_start_streaming_portal(
    state: &mut SessionState,
    runtime: &ServerRuntime,
    portal: &StoredPortal,
    stmt_deadline: Option<Instant>,
) -> Result<Option<super::portal_stream::StreamingPortal>> {
    let BoundStatement::Sql { prepared, .. } = &portal.bound_stmt else {
        return Ok(None);
    };
    if !prepared.is_select() || prepared.is_locking_select() {
        return Ok(None);
    }
    let is_dirty = state
        .sql
        .txn()
        .is_some_and(|tx| tx.has_writes() || tx.has_staged_ddl());
    if is_dirty {
        return Ok(None);
    }
    let open_streaming = state
        .portals
        .values()
        .filter(|p| matches!(p.executed, Some(PortalResult::Streaming(_))))
        .count();
    if open_streaming >= super::portal_stream::MAX_STREAMING_PORTALS_PER_CONN {
        return Ok(None);
    }
    check_not_aborted(state, false)?;
    state.sql.ensure_implicit(true)?;
    let owned_ro = if let Some(tx) = state.sql.txn() {
        state.session.read_at(tx.snapshot().read_ts)?
    } else {
        state.session.begin_read_only()?
    };
    state.sql.mark_snapshot_used();
    let max_global = runtime
        .max_connections
        .unwrap_or(64)
        .saturating_mul(2)
        .max(8);
    let search_path = rizzdb_query::parse_search_path(state.sql.gucs().search_path());
    super::portal_stream::StreamingPortal::try_start(
        owned_ro,
        Arc::clone(prepared),
        Arc::clone(&portal.params),
        &portal.result_formats,
        portal.described.as_deref(),
        state.query_pool.clone(),
        &state.session_pool,
        state.engine.memory_manager(),
        search_path,
        state.sql.gucs().time_zone().clone(),
        state.sql.gucs().effective_transaction_read_only(),
        Arc::clone(state.sql.seq_state()),
        &state.cancel_flag,
        Arc::clone(&state.pressure),
        state.pid,
        &state.shutdown,
        stmt_deadline,
        super::simple::build_disconnect_hook(state),
        Arc::clone(&runtime.streaming_portals),
        max_global,
    )
}

pub(super) fn handle_execute(
    stream: &mut ClientStream,
    state: &mut SessionState,
    runtime: &ServerRuntime,
    body: &[u8],
) -> std::result::Result<(), crate::copy::CopyError> {
    let mut off = 0;
    let portal_name = read_cstr(body, &mut off)?;
    let max_rows = read_i32(body, &mut off)?;
    let max_rows = if max_rows <= 0 {
        usize::MAX
    } else {
        max_rows as usize
    };

    runtime
        .metrics
        .queries_total
        .fetch_add(1, Ordering::Relaxed);

    if state.in_implicit_transaction() && state.cancel_flag.load(Ordering::Acquire) {
        return Err(state.cancel_slot.reason().to_error().into());
    }

    // Take portal out temporarily so we can mutate `state` cleanly, then re-insert if suspended.
    let mut portal = state.portals.remove(&portal_name).ok_or_else(|| {
        if state.sql.is_aborted() {
            Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::InFailedSqlTransaction,
                message:
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .to_owned(),
            }
        } else {
            Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("portal {portal_name:?} does not exist"),
            }
        }
    })?;

    let stmt_deadline = crate::clock::opt_deadline(state.effective_statement_timeout());
    if portal.executed.is_none() {
        let bypasses = match &portal.bound_stmt {
            BoundStatement::Empty => true,
            BoundStatement::Control(cmd) => cmd.bypasses_memory_pressure(),
            BoundStatement::Sql { .. } => false,
        };
        if !bypasses {
            runtime.pressure.admit_query()?;
        }
        // Fast streaming path: unbounded Execute (`max_rows == 0`) on a `SELECT` writes `DataRow`
        // batches directly to the wire without materializing the full result set in RAM.
        if max_rows == usize::MAX
            && let BoundStatement::Sql { prepared, .. } = &portal.bound_stmt
            && prepared.is_select()
            && !prepared.is_locking_select()
        {
            let prepared = Arc::clone(prepared);
            let res = stream_prepared_select(
                stream,
                state,
                &prepared,
                &portal.params,
                &portal.result_formats,
                false,
                portal.described.as_deref(),
                true,
            );
            if res.is_ok() {
                portal.executed = Some(PortalResult::Completed { is_query: true });
                portal.result_bytes = 0;
                state.portals.insert(portal_name, portal);
            }
            return res.map_err(Into::into);
        }
        if let BoundStatement::Control(ControlCommand::Copy(spec)) = &portal.bound_stmt {
            let spec = spec.clone();
            check_not_aborted(state, false)?;
            state.sql.ensure_implicit(true)?;
            let res = run_copy_from_stdin(stream, state, &spec, stmt_deadline);
            if res.is_ok() {
                portal.executed = Some(PortalResult::Completed { is_query: false });
                portal.result_bytes = 0;
                state.portals.insert(portal_name, portal);
            }
            return res;
        }
        if max_rows < usize::MAX
            && let Some(sp) = try_start_streaming_portal(state, runtime, &portal, stmt_deadline)?
        {
            portal.executed = Some(PortalResult::Streaming(Box::new(sp)));
        }
        if portal.executed.is_none() {
            let exec_res = match &portal.bound_stmt {
                BoundStatement::Empty => Ok(PortalResult::Empty),
                BoundStatement::Control(cmd) => {
                    let cmd = cmd.clone();
                    execute_control(
                        state,
                        runtime,
                        &cmd,
                        &portal.result_formats,
                        false,
                        true,
                        stmt_deadline,
                    )
                }
                BoundStatement::Sql { prepared, .. } => {
                    let prepared = Arc::clone(prepared);
                    execute_prepared_sql(
                        state,
                        &prepared,
                        &portal.params,
                        &portal.result_formats,
                        true,
                        false,
                        stmt_deadline,
                    )
                }
            };
            if let (Ok(PortalResult::Rows { rs, .. }), described) = (&exec_res, &portal.described) {
                check_described_shape(described.as_deref(), rs.columns())?;
            }
            match exec_res {
                Ok(res) => portal.executed = Some(res),
                Err(err) => {
                    // Only re-insert unexecuted portal if transaction didn't clear portals.
                    if !state.sql.is_aborted() {
                        state.portals.insert(portal_name, portal);
                    }
                    return Err(err.into());
                }
            }
        }
    }

    let write_deadline = stmt_deadline;
    let mut done = true;
    let mut completed_is_query = false;
    {
        let StoredPortal {
            executed,
            result_bytes,
            params_bytes,
            ..
        } = &mut portal;
        let Some(exec) = executed.as_mut() else {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::ObjectNotInPrerequisiteState,
                message: format!("portal \"{portal_name}\" has no execution state"),
            }
            .into());
        };
        match exec {
            PortalResult::Completed { is_query: true } => {
                write_command_complete(stream, "SELECT 0")
                    .map_err(|e| crate::io_err("pgwire_write", e))?;
                completed_is_query = true;
            }
            PortalResult::Completed { is_query: false } => {
                state.portals.insert(portal_name.clone(), portal);
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::ObjectNotInPrerequisiteState,
                    message: format!("portal \"{portal_name}\" cannot be run"),
                }
                .into());
            }
            PortalResult::Empty => {
                write_empty_query(stream).map_err(|e| crate::io_err("pgwire_write", e))?;
            }
            PortalResult::Command {
                tag,
                param_statuses,
            } => {
                for (k, v) in param_statuses.iter() {
                    write_param_status(stream, k, v)
                        .map_err(|e| crate::io_err("pgwire_write", e))?;
                }
                write_command_complete(stream, tag)
                    .map_err(|e| crate::io_err("pgwire_write", e))?;
            }
            PortalResult::NoticeAndCommand { code, notice, tag } => {
                write_notice(stream, code, notice).map_err(|e| crate::io_err("pgwire_write", e))?;
                write_command_complete(stream, tag)
                    .map_err(|e| crate::io_err("pgwire_write", e))?;
            }
            PortalResult::Streaming(sp) => {
                let other_result_bytes: usize =
                    state.portals.values().map(|p| p.result_bytes).sum();
                let other_conn_bytes = state.total_session_bytes().saturating_add(*params_bytes);
                let finished = sp.emit_rows(
                    stream,
                    max_rows,
                    state.query_pool.as_ref(),
                    &state.session_pool,
                    other_result_bytes,
                    other_conn_bytes,
                    &state.cancel_flag,
                    &state.shutdown,
                    write_deadline,
                    &mut state.row_scratch,
                )?;
                done = finished;
                completed_is_query = true;
                *result_bytes = sp.suspended_bytes();
            }
            PortalResult::Rows {
                rs,
                formats,
                cursor,
                tag,
                enums,
                mem,
                session_mem,
            } => {
                let total = rs.row_count();
                let remaining = total.saturating_sub(*cursor);
                let take = remaining.min(max_rows);
                let will_suspend = *cursor + take < total;
                if will_suspend {
                    let suspended_bytes = estimate_result_set_bytes(rs);
                    let max_result = state.session_pool.max_portal_result_bytes_per_conn();
                    let per_conn_cap = state.session_pool.per_conn_limit();
                    let existing_result_bytes: usize =
                        state.portals.values().map(|p| p.result_bytes).sum();
                    let total_result_bytes = existing_result_bytes.saturating_add(suspended_bytes);
                    if total_result_bytes > max_result {
                        return Err(Error::MemoryBudgetExceeded {
                            used: total_result_bytes,
                            budget: max_result,
                        }
                        .into());
                    }
                    let total_conn_bytes = state
                        .total_session_bytes()
                        .saturating_add(*params_bytes)
                        .saturating_add(suspended_bytes);
                    if total_conn_bytes > per_conn_cap {
                        return Err(Error::MemoryBudgetExceeded {
                            used: total_conn_bytes,
                            budget: per_conn_cap,
                        }
                        .into());
                    }
                    // Adopt the query-pool reservation into `SessionMemoryPool` (or reserve fresh
                    // for control results / unmetered queries) without double-charging.
                    if session_mem.is_none() {
                        *session_mem = Some(
                            state
                                .session_pool
                                .adopt_or_reserve(mem.take(), suspended_bytes)?,
                        );
                    }
                    *result_bytes = suspended_bytes;
                }
                {
                    let mut guarded = CancelFlagGuard::new(
                        stream,
                        Arc::clone(&state.cancel_flag),
                        write_deadline,
                    );
                    for (idx, row) in rs.rows().skip(*cursor).take(take).enumerate() {
                        check_frame_cancel_or_timeout(&state.cancel_flag, write_deadline, idx)?;
                        write_row_view(
                            &mut *guarded,
                            row,
                            formats,
                            state.sql.gucs().time_zone(),
                            &|id| enums.get(id),
                            &mut state.row_scratch,
                        )
                        .map_err(|e| crate::io_err("pgwire_write", e))?;
                    }
                }
                *cursor += take;
                if will_suspend {
                    done = false;
                } else {
                    write_command_complete(stream, tag)
                        .map_err(|e| crate::io_err("pgwire_write", e))?;
                    completed_is_query = true;
                }
            }
        }
    }

    if !done {
        write_portal_suspended(stream).map_err(|e| crate::io_err("pgwire_write", e))?;
        state.portals.insert(portal_name, portal);
    } else if !matches!(
        portal.bound_stmt,
        BoundStatement::Control(
            ControlCommand::Commit
                | ControlCommand::Rollback
                | ControlCommand::RollbackToSavepoint(_)
                | ControlCommand::Discard(_)
                | ControlCommand::CloseAll
        )
    ) {
        // Retain completed portal (releasing materialized rows/memory) until Close, re-Bind of
        // the unnamed portal, or transaction end — matching PostgreSQL extended-query semantics.
        portal.executed = Some(PortalResult::Completed {
            is_query: completed_is_query,
        });
        portal.result_bytes = 0;
        state.portals.insert(portal_name, portal);
    }
    Ok(())
}

pub(super) fn handle_close(state: &mut SessionState, body: &[u8]) -> Result<()> {
    let kind = *body.first().ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: "empty Close message".to_owned(),
    })?;
    let mut off = 1;
    let name = read_cstr(body, &mut off)?;
    match kind {
        b'S' => {
            state.remove_statement(&name);
            Ok(())
        }
        b'P' => {
            state.portals.remove(&name);
            Ok(())
        }
        other => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("invalid Close target {}", format_wire_tag(other)),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    fn test_session_state() -> (SessionState, Arc<rizzdb_core::MemoryManager>) {
        let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(rizzdb_log::SimVfs::new(0));
        let engine = Arc::new(
            rizzdb_txn::Engine::create(vfs, rizzdb_txn::EngineConfig::default()).expect("engine"),
        );
        let mgr = engine.memory_manager();
        let session_pool = crate::SessionMemoryPool::new(Arc::clone(&mgr), None, None, None);
        let pressure = crate::MemoryPressureController::new(None);
        let gucs = rizzdb_query::SessionGucs::try_from_startup_with_timeout(&[], None)
            .expect("default gucs");
        let cancel_slot = crate::CancelSlot::new();
        let cancel_flag = Arc::clone(cancel_slot.flag());
        let state = SessionState {
            pid: 1,
            session: engine.session(),
            sql: rizzdb_query::SqlSession::new(Arc::downgrade(&engine), gucs),
            engine,
            query_pool: None,
            session_pool,
            pressure,
            statements: rizzdb_core::FxMap::new(),
            statements_bytes: 0,
            portals: rizzdb_core::FxMap::new(),
            row_scratch: Vec::new(),
            skip_until_sync: false,
            cancel_flag,
            cancel_slot,
            shutdown: Arc::new(AtomicBool::new(false)),
            max_statement_timeout: None,
            frame_timeout: Duration::from_secs(1),
            allow_maintenance: false,
            disconnect_tcp: None,
        };
        (state, mgr)
    }

    fn bind_body_with_param_len(param_len: i32) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(0); // portal name ""
        body.push(0); // stmt name ""
        body.extend_from_slice(&0i16.to_be_bytes()); // num_param_fmts
        body.extend_from_slice(&1i16.to_be_bytes()); // num_params
        body.extend_from_slice(&param_len.to_be_bytes()); // declared param byte length
        body
    }

    #[test]
    fn handle_bind_rejects_truncated_and_i32_max_param_len_without_panic() {
        let (mut state, mgr) = test_session_state();
        for param_len in [50, i32::MAX] {
            let mut buf =
                rizzdb_core::TrackedBuf::new(Arc::clone(&mgr), rizzdb_core::MemoryClass::Query);
            buf.try_extend_from_slice(&bind_body_with_param_len(param_len))
                .expect("buf");
            let err = handle_bind(&mut state, buf, None)
                .expect_err(&format!("expected syntax error for param_len={param_len}"));
            assert!(
                matches!(
                    err,
                    Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        ..
                    }
                ),
                "param_len={param_len}: got {err:?}"
            );
        }
    }
}
