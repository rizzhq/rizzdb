//! SQL DDL and transactional/autocommit statement dispatch (`ADR-0061`, `ADR-0062`).

use super::dml::{
    build_table_constraints, exec_delete, exec_insert, exec_update, validate_table_checks,
};
use super::*;

pub(super) fn with_stmt_savepoint<T>(
    txn: &mut Txn<'_>,
    f: impl FnOnce(&mut Txn<'_>) -> Result<T>,
) -> Result<T> {
    let sp = txn.savepoint();
    match f(txn) {
        Ok(res) => {
            txn.release_savepoint(sp);
            Ok(res)
        }
        Err(e) => {
            txn.rollback_to(sp);
            Err(e)
        }
    }
}

/// [`with_stmt_savepoint`] for a statement `f` may decline (`None`): its writes are rolled
/// back unless it ran and succeeded.
fn with_stmt_savepoint_opt<T>(
    txn: &mut Txn<'_>,
    f: impl FnOnce(&mut Txn<'_>) -> Option<Result<T>>,
) -> Option<Result<T>> {
    let sp = txn.savepoint();
    let res = f(txn);
    match &res {
        Some(Ok(_)) | None => txn.release_savepoint(sp),
        Some(Err(_)) => txn.rollback_to(sp),
    }
    res
}

pub(super) fn exec_stmt_in_txn(
    txn: &mut Txn<'_>,
    stmt: &Statement,
    params: &[Value],
) -> Result<SqlResult> {
    match stmt {
        Statement::Select(select) => {
            let bound = subst_select(select, params)?;
            Ok(SqlResult::Query(exec_select(txn, &bound)?))
        }
        Statement::Explain {
            logical,
            analyze,
            query,
        } => {
            let bound = subst_select(query, params)?;
            Ok(SqlResult::Explain(exec_explain(
                txn, &bound, *logical, *analyze,
            )?))
        }
        Statement::Insert {
            table,
            columns,
            source,
            on_conflict,
            returning,
        } => {
            let old = |txn: &mut Txn<'_>| {
                with_stmt_savepoint(txn, |txn| {
                    exec_insert(
                        txn,
                        table,
                        columns.as_deref(),
                        source,
                        on_conflict.as_ref(),
                        returning.as_deref(),
                        params,
                    )
                })
            };
            if let Some(res) = with_stmt_savepoint_opt(txn, |txn| super::routed::write(txn, stmt, params)) {
                return res;
            }
            #[cfg(feature = "testing")]
            return super::engine_diff::write(txn, stmt, params, old);
            #[cfg(not(feature = "testing"))]
            old(txn)
        }
        Statement::Update {
            table,
            assignments,
            filter,
            returning,
        } => {
            let bound_filter = filter.as_ref().map(|f| subst_expr(f, params)).transpose()?;
            let old = |txn: &mut Txn<'_>| {
                with_stmt_savepoint(txn, |txn| {
                    exec_update(
                        txn,
                        table,
                        assignments,
                        bound_filter.as_ref(),
                        returning.as_deref(),
                        params,
                    )
                })
            };
            if let Some(res) = with_stmt_savepoint_opt(txn, |txn| super::routed::write(txn, stmt, params)) {
                return res;
            }
            #[cfg(feature = "testing")]
            return super::engine_diff::write(txn, stmt, params, old);
            #[cfg(not(feature = "testing"))]
            old(txn)
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            let bound_filter = filter.as_ref().map(|f| subst_expr(f, params)).transpose()?;
            let old = |txn: &mut Txn<'_>| {
                with_stmt_savepoint(txn, |txn| {
                    exec_delete(
                        txn,
                        table,
                        bound_filter.as_ref(),
                        returning.as_deref(),
                        params,
                    )
                })
            };
            if let Some(res) = with_stmt_savepoint_opt(txn, |txn| super::routed::write(txn, stmt, params)) {
                return res;
            }
            #[cfg(feature = "testing")]
            return super::engine_diff::write(txn, stmt, params, old);
            #[cfg(not(feature = "testing"))]
            old(txn)
        }
        Statement::Truncate { table } => {
            let table_id = txn.table(table)?;
            fk::check_no_external_fk_dependents(txn, table_id)?;
            let est = txn.table_rows_estimate(table_id);
            let approx_rows = if est.is_some_and(|n| n > 4096) {
                est.unwrap_or(0)
            } else {
                let mut count = 0u64;
                for batch in txn.table_columns(table_id, &[], &[])? {
                    count += batch?.len() as u64;
                    if count > 4096 {
                        break;
                    }
                }
                if count > 4096 {
                    est.unwrap_or(count)
                } else {
                    count
                }
            };
            with_stmt_savepoint(txn, |txn| {
                txn.truncate_table(table_id)?;
                Ok(SqlResult::Affected(
                    usize::try_from(approx_rows).unwrap_or(usize::MAX),
                ))
            })
        }
        Statement::CreateTable {
            name,
            if_not_exists,
            columns,
            primary_key,
            storage,
            default_exprs,
            checks,
            unique_constraints,
            foreign_keys,
            type_bounds,
        } => with_stmt_savepoint(txn, |txn| {
            let (input, constraints, resolved_uniques) = prepare_create_table_ddl(
                txn,
                name,
                columns,
                primary_key,
                default_exprs,
                checks,
                unique_constraints,
                foreign_keys,
                type_bounds,
            )?;
            let _ = txn.create_table_with_unique_indexes(
                input,
                *storage,
                constraints,
                resolved_uniques,
                *if_not_exists,
            )?;
            Ok(SqlResult::Ddl)
        }),
        Statement::CreateIndex {
            name,
            if_not_exists,
            table,
            columns,
            desc,
            bands,
            unique,
            bitmap,
            fulltext,
        } => with_stmt_savepoint(txn, |txn| {
            let table_id = txn.table(table)?;
            let def = txn.table_def(table_id)?;
            let mut col_ids = Vec::with_capacity(columns.len());
            for col_name in columns {
                let id = live_col_ci(&def, col_name).ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
                col_ids.push(id);
            }
            let kind = if *fulltext {
                rizzdb_core::IndexKind::Fulltext { columns: col_ids }
            } else if *bitmap {
                if col_ids.len() == 1 && bands[0].is_none() {
                    if def.columns[col_ids[0].index()].data_type == rizzdb_core::DataType::Json {
                        rizzdb_core::IndexKind::JsonBitmap { column: col_ids[0] }
                    } else {
                        rizzdb_core::IndexKind::Bitmap {
                            columns: vec![rizzdb_core::BitmapColumn {
                                column: col_ids[0],
                                bands: None,
                            }],
                        }
                    }
                } else {
                    let cols = col_ids
                        .into_iter()
                        .zip(bands)
                        .map(|(column, bounds)| {
                            let bands = bounds
                                .as_ref()
                                .map(|b| {
                                    let ty = def.columns[column.index()].data_type;
                                    rizzdb_core::Bands::new(ty, b.clone())
                                })
                                .transpose()?;
                            Ok(rizzdb_core::BitmapColumn { column, bands })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    rizzdb_core::IndexKind::Bitmap { columns: cols }
                }
            } else {
                rizzdb_core::IndexKind::Ordered {
                    columns: col_ids,
                    desc: desc.clone(),
                    unique: *unique,
                }
            };
            let _ = txn.create_index_def(name, table_id, kind, *if_not_exists)?;
            Ok(SqlResult::Ddl)
        }),
        Statement::DropIndex { name } => with_stmt_savepoint(txn, |txn| {
            let Some(idx_id) = txn.index(name) else {
                return Err(Error::InvalidQuery {
                    message: format!("unknown index {name:?}"),
                });
            };
            fk::check_drop_index_fks(txn, idx_id)?;
            txn.drop_index(idx_id)?;
            Ok(SqlResult::Ddl)
        }),
        Statement::DropTable { name, if_exists } => with_stmt_savepoint(txn, |txn| {
            let found = txn.table(name);
            match found {
                Ok(table_id) => {
                    fk::check_no_external_fk_dependents(txn, table_id)?;
                    txn.drop_table(table_id)?;
                    Ok(SqlResult::Ddl)
                }
                Err(Error::UnknownTableName { .. }) if *if_exists => Ok(SqlResult::Ddl),
                Err(e) => Err(e),
            }
        }),
        Statement::AlterTable { table, op } => with_stmt_savepoint(txn, |txn| {
            let table_id = txn.table(table)?;
            let def = txn.table_def(table_id)?;
            match op {
                AlterTableOp::AddColumn {
                    column,
                    default,
                    type_bound,
                } => {
                    let coerced_default =
                        default.clone().coerce_numeric_literal(column.data_type)?;
                    let _ = txn.add_column_with_bound(
                        table_id,
                        column.clone(),
                        coerced_default,
                        *type_bound,
                    )?;
                }
                AlterTableOp::DropColumn { name } => {
                    let cid = live_col_ci(&def, name)
                        .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                    let col_name = &def.columns[cid.index()].name;
                    for chk in &def.constraints.checks {
                        if check_reads_column(&def, &chk.expr, cid) {
                            return Err(Error::InvalidQuery {
                                message: format!(
                                    "cannot drop column {col_name:?} because a CHECK constraint depends on it"
                                ),
                            });
                        }
                    }
                    fk::check_drop_column_fks(txn, table_id, &def, cid)?;
                    txn.drop_column(table_id, cid)?;
                }
                AlterTableOp::RenameColumn { old_name, new_name } => {
                    let cid =
                        live_col_ci(&def, old_name).ok_or_else(|| Error::UnknownColumnName {
                            name: old_name.clone(),
                        })?;
                    let preview = def.evolve(
                        &rizzdb_core::SchemaChange::RenameColumn {
                            column: cid,
                            name: new_name.clone(),
                        },
                        rizzdb_core::Timestamp::new(1),
                        1,
                    )?;
                    validate_table_checks(&preview)?;
                    txn.rename_column(table_id, cid, new_name)?;
                }
            }
            Ok(SqlResult::Ddl)
        }),
        Statement::Checkpoint | Statement::CompactTable { .. } => Err(Error::InvalidQuery {
            message: "CHECKPOINT and COMPACT cannot run inside a transaction block".to_owned(),
        }),
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. }
        | Statement::RollbackToSavepoint { .. } => Err(Error::InvalidQuery {
            message: "transaction control statements (BEGIN, COMMIT, ROLLBACK, SAVEPOINT) must be executed via Connection::execute or pgwire".to_owned(),
        }),
    }
}

type PreparedCreateTable = (
    TableDefInput,
    rizzdb_core::TableConstraints,
    Vec<(String, Vec<ColumnId>)>,
);

#[allow(clippy::too_many_arguments)]
fn prepare_create_table_ddl(
    ro: &Txn<'_>,
    name: &str,
    columns: &[rizzdb_core::ColumnDef],
    primary_key: &[String],
    default_exprs: &[(String, String)],
    checks: &[CheckConstraint],
    unique_constraints: &[(Option<String>, Vec<String>)],
    foreign_keys: &[rizzdb_sql::ast::ParsedForeignKey],
    type_bounds: &[(String, rizzdb_core::ColumnTypeBound)],
) -> Result<PreparedCreateTable> {
    rizzdb_sql::Limit::Columns.check(columns.len(), || format!("table {name:?}"))?;
    let col_index: HashMap<&str, ColumnId> = columns
        .iter()
        .enumerate()
        .map(|(pos, c)| {
            let cid = ColumnId::new(u16::try_from(pos).map_err(|_| Error::InvalidSchema {
                message: format!("table {name:?} has too many columns"),
            })?);
            Ok((c.name.as_str(), cid))
        })
        .collect::<Result<_>>()?;
    let mut pk_ids = Vec::with_capacity(primary_key.len());
    for pk_name in primary_key {
        let &cid = col_index
            .get(pk_name.as_str())
            .ok_or_else(|| Error::UnknownColumnName {
                name: pk_name.clone(),
            })?;
        pk_ids.push(cid);
    }
    // Validate UNIQUE constraints before creating the table so invalid column lists never
    // leave a partial table behind.
    let mut resolved_uniques: Vec<(String, Vec<ColumnId>)> =
        Vec::with_capacity(unique_constraints.len());
    let mut used_unique_names: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(unique_constraints.len());
    let mut base_counters: HashMap<String, usize> = HashMap::new();
    for (opt_name, cols) in unique_constraints {
        crate::budget::check_cancel()?;
        if cols.is_empty() {
            return Err(Error::InvalidQuery {
                message: "UNIQUE constraint must specify at least one column".to_owned(),
            });
        }
        let mut col_ids = Vec::with_capacity(cols.len());
        let mut canonical_names = Vec::with_capacity(cols.len());
        for col_name in cols {
            let &cid =
                col_index
                    .get(col_name.as_str())
                    .ok_or_else(|| Error::UnknownColumnName {
                        name: col_name.clone(),
                    })?;
            if col_ids.contains(&cid) {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "column {col_name:?} specified more than once in UNIQUE constraint"
                    ),
                });
            }
            col_ids.push(cid);
            canonical_names.push(columns[cid.index()].name.as_str());
        }
        let idx_name = if let Some(explicit) = opt_name {
            used_unique_names.insert(explicit.clone());
            explicit.clone()
        } else {
            let base_name = format!("{name}_{}_key", canonical_names.join("_"));
            if used_unique_names.insert(base_name.clone()) {
                base_name
            } else {
                let counter = base_counters.entry(base_name.clone()).or_insert(1);
                loop {
                    let candidate = format!("{base_name}_{}", *counter);
                    *counter += 1;
                    if used_unique_names.insert(candidate.clone()) {
                        break candidate;
                    }
                }
            }
        };
        resolved_uniques.push((idx_name, col_ids));
    }
    let resolved_fks =
        fk::resolve_create_table_fks(ro, name, columns, &pk_ids, &resolved_uniques, foreign_keys)?;
    let constraints = build_table_constraints(
        name,
        columns,
        default_exprs,
        checks,
        resolved_fks,
        type_bounds,
    )?;
    let input = TableDefInput {
        name: name.to_owned(),
        columns: columns.to_vec(),
        primary_key: pk_ids,
    };
    Ok((input, constraints, resolved_uniques))
}

pub(super) fn exec_stmt_on_engine(
    engine: &Engine,
    stmt: &Statement,
    params: &[Value],
) -> Result<SqlResult> {
    match stmt {
        Statement::Select(select) => {
            let ro = engine.begin_read_only();
            let bound = subst_select(select, params)?;
            Ok(SqlResult::Query(exec_select(&ro, &bound)?))
        }
        Statement::Explain {
            logical,
            analyze,
            query,
        } => {
            let ro = engine.begin_read_only();
            let bound = subst_select(query, params)?;
            Ok(SqlResult::Explain(exec_explain(
                &ro, &bound, *logical, *analyze,
            )?))
        }
        Statement::Insert {
            table,
            columns,
            source,
            on_conflict,
            returning,
        } => {
            let mut tx = engine.begin();
            let old = |tx: &mut Txn<'_>| {
                exec_insert(
                    tx,
                    table,
                    columns.as_deref(),
                    source,
                    on_conflict.as_ref(),
                    returning.as_deref(),
                    params,
                )
            };
            if let Some(res) = super::routed::write(&mut tx, stmt, params) {
                let res = res?;
                tx.commit()?;
                return Ok(res);
            }
            #[cfg(feature = "testing")]
            let res = super::engine_diff::write(&mut tx, stmt, params, old)?;
            #[cfg(not(feature = "testing"))]
            let res = old(&mut tx)?;
            tx.commit()?;
            Ok(res)
        }
        Statement::Update {
            table,
            assignments,
            filter,
            returning,
        } => {
            let bound_filter = filter.as_ref().map(|f| subst_expr(f, params)).transpose()?;
            let mut tx = engine.begin();
            let old = |tx: &mut Txn<'_>| {
                exec_update(
                    tx,
                    table,
                    assignments,
                    bound_filter.as_ref(),
                    returning.as_deref(),
                    params,
                )
            };
            if let Some(res) = super::routed::write(&mut tx, stmt, params) {
                let res = res?;
                tx.commit()?;
                return Ok(res);
            }
            #[cfg(feature = "testing")]
            let res = super::engine_diff::write(&mut tx, stmt, params, old)?;
            #[cfg(not(feature = "testing"))]
            let res = old(&mut tx)?;
            tx.commit()?;
            Ok(res)
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            let bound_filter = filter.as_ref().map(|f| subst_expr(f, params)).transpose()?;
            let mut tx = engine.begin();
            let old = |tx: &mut Txn<'_>| {
                exec_delete(
                    tx,
                    table,
                    bound_filter.as_ref(),
                    returning.as_deref(),
                    params,
                )
            };
            if let Some(res) = super::routed::write(&mut tx, stmt, params) {
                let res = res?;
                tx.commit()?;
                return Ok(res);
            }
            #[cfg(feature = "testing")]
            let res = super::engine_diff::write(&mut tx, stmt, params, old)?;
            #[cfg(not(feature = "testing"))]
            let res = old(&mut tx)?;
            tx.commit()?;
            Ok(res)
        }
        Statement::CreateTable {
            name,
            if_not_exists,
            columns,
            primary_key,
            storage,
            default_exprs,
            checks,
            unique_constraints,
            foreign_keys,
            type_bounds,
        } => {
            let ro = engine.begin_read_only();
            let (input, constraints, resolved_uniques) = prepare_create_table_ddl(
                &ro,
                name,
                columns,
                primary_key,
                default_exprs,
                checks,
                unique_constraints,
                foreign_keys,
                type_bounds,
            )?;
            drop(ro);
            let _ = engine.create_table_with_unique_indexes(
                input,
                *storage,
                constraints,
                resolved_uniques,
                *if_not_exists,
            )?;
            Ok(SqlResult::Ddl)
        }
        Statement::CreateIndex {
            name,
            if_not_exists,
            table,
            columns,
            desc,
            bands,
            unique,
            bitmap,
            fulltext,
        } => {
            let ro = engine.begin_read_only();
            let table_id = ro.table(table)?;
            let def = ro.table_def(table_id)?;
            drop(ro);
            let mut col_ids = Vec::with_capacity(columns.len());
            for col_name in columns {
                let id = live_col_ci(&def, col_name).ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
                col_ids.push(id);
            }
            let res = if *fulltext {
                engine.create_fulltext_index(name, table_id, col_ids)
            } else if *bitmap {
                if col_ids.len() == 1 && bands[0].is_none() {
                    if def.columns[col_ids[0].index()].data_type == rizzdb_core::DataType::Json {
                        engine.create_json_bitmap_index(name, table_id, col_ids[0])
                    } else {
                        engine.create_index(name, table_id, col_ids[0])
                    }
                } else {
                    let cols = col_ids
                        .into_iter()
                        .zip(bands)
                        .map(|(column, bounds)| {
                            let bands = bounds
                                .as_ref()
                                .map(|b| {
                                    let ty = def.columns[column.index()].data_type;
                                    rizzdb_core::Bands::new(ty, b.clone())
                                })
                                .transpose()?;
                            Ok(rizzdb_core::BitmapColumn { column, bands })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    engine.create_bitmap_index(name, table_id, &cols)
                }
            } else {
                let created = engine.create_ordered_index_with_desc(
                    name,
                    table_id,
                    col_ids,
                    desc.clone(),
                    *unique,
                );
                match created {
                    Ok((idx_id, ts)) => {
                        // Wait synchronously for backfill, uniqueness validation, and `IndexReady`
                        // before returning success to SQL callers (PostgreSQL `CREATE [UNIQUE]
                        // INDEX` semantics; ADR-0030 online engine API remains available below SQL).
                        loop {
                            if let Err(cancel_err) = crate::budget::check_cancel_now() {
                                let _ = engine.drop_index(idx_id);
                                return Err(cancel_err);
                            }
                            match engine
                                .wait_index_ready(idx_id, std::time::Duration::from_millis(50))
                            {
                                Ok(_) => break Ok((idx_id, ts)),
                                Err(Error::NotCovered { .. }) => continue,
                                Err(e) => {
                                    // Clean up any non-dropped failed index (for `UniqueViolation`
                                    // the builder already dropped it, so `drop_index` is a no-op).
                                    let _ = engine.drop_index(idx_id);
                                    break Err(e);
                                }
                            }
                        }
                    }
                    Err(e) => Err(e),
                }
            };
            match res {
                Ok(_) => Ok(SqlResult::Ddl),
                Err(Error::TableExists { .. }) if *if_not_exists => Ok(SqlResult::Ddl),
                Err(e) => Err(e),
            }
        }
        Statement::DropIndex { name } => {
            let ro = engine.begin_read_only();
            let found = ro.index(name);
            if let Some(idx_id) = found {
                fk::check_drop_index_fks(&ro, idx_id)?;
            }
            drop(ro);
            let Some(idx_id) = found else {
                return Err(Error::InvalidQuery {
                    message: format!("unknown index {name:?}"),
                });
            };
            let _ = engine.drop_index(idx_id)?;
            Ok(SqlResult::Ddl)
        }
        Statement::DropTable { name, if_exists } => {
            let ro = engine.begin_read_only();
            let found = ro.table(name);
            if let Ok(table_id) = found {
                fk::check_no_external_fk_dependents(&ro, table_id)?;
            }
            drop(ro);
            match found {
                Ok(table_id) => {
                    let _ = engine.drop_table(table_id)?;
                    Ok(SqlResult::Ddl)
                }
                Err(Error::UnknownTableName { .. }) if *if_exists => Ok(SqlResult::Ddl),
                Err(e) => Err(e),
            }
        }
        Statement::AlterTable { table, op } => {
            let ro = engine.begin_read_only();
            let table_id = ro.table(table)?;
            let def = ro.table_def(table_id)?;
            match op {
                AlterTableOp::AddColumn {
                    column,
                    default,
                    type_bound,
                } => {
                    drop(ro);
                    let coerced_default =
                        default.clone().coerce_numeric_literal(column.data_type)?;
                    let _ = engine.add_column_with_bound(
                        table_id,
                        column.clone(),
                        coerced_default,
                        *type_bound,
                    )?;
                }
                AlterTableOp::DropColumn { name } => {
                    let cid = live_col_ci(&def, name)
                        .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
                    let col_name = &def.columns[cid.index()].name;
                    for chk in &def.constraints.checks {
                        if check_reads_column(&def, &chk.expr, cid) {
                            return Err(Error::InvalidQuery {
                                message: format!(
                                    "cannot drop column {col_name:?} because a CHECK constraint depends on it"
                                ),
                            });
                        }
                    }
                    fk::check_drop_column_fks(&ro, table_id, &def, cid)?;
                    drop(ro);
                    let _ = engine.drop_column(table_id, cid)?;
                }
                AlterTableOp::RenameColumn { old_name, new_name } => {
                    drop(ro);
                    let cid =
                        live_col_ci(&def, old_name).ok_or_else(|| Error::UnknownColumnName {
                            name: old_name.clone(),
                        })?;
                    let preview = def.evolve(
                        &rizzdb_core::SchemaChange::RenameColumn {
                            column: cid,
                            name: new_name.clone(),
                        },
                        rizzdb_core::Timestamp::new(1),
                        1,
                    )?;
                    validate_table_checks(&preview)?;
                    let _ = engine.rename_column(table_id, cid, new_name)?;
                }
            }
            Ok(SqlResult::Ddl)
        }
        Statement::Truncate { table } => {
            let ro = engine.begin_read_only();
            let table_id = ro.table(table)?;
            fk::check_no_external_fk_dependents(&ro, table_id)?;
            drop(ro);
            let (_, removed, _) = engine.truncate_table(table_id)?;
            Ok(SqlResult::Affected(
                usize::try_from(removed).unwrap_or(usize::MAX),
            ))
        }
        Statement::Checkpoint => {
            engine.checkpoint_flushing()?;
            Ok(SqlResult::Ddl)
        }
        Statement::CompactTable { table } => {
            let table_id = engine.begin_read_only().table(table)?;
            engine.checkpoint_flushing()?;
            match engine.lsm_compact_all(table_id) {
                Ok(()) => Ok(SqlResult::Ddl),
                // The internal Reference test authority has no LSM runs; treating COMPACT as a
                // post-checkpoint no-op lets sqllogictest suites run unchanged across Reference,
                // Lsm, and Column (ADR-0054).
                Err(Error::Unsupported { message }) if message.ends_with("is not an LSM table") => {
                    Ok(SqlResult::Ddl)
                }
                Err(e) => Err(e),
            }
        }
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. }
        | Statement::RollbackToSavepoint { .. } => Err(Error::InvalidQuery {
            message: "transaction control statements (BEGIN, COMMIT, ROLLBACK, SAVEPOINT) must be executed via Connection::execute or pgwire".to_owned(),
        }),
    }
}

/// Whether the stored `CHECK` expression `sql` of `def` reads column `cid`, by the binder's
/// name rule.
fn check_reads_column(def: &TableDef, sql: &str, cid: ColumnId) -> bool {
    parse_sql_expr(sql)
        .and_then(|e| {
            rizzdb_sql::row_bind::BoundRowExpr::bind(
                &e,
                rizzdb_sql::row_bind::RowScope::Table(def),
                rizzdb_sql::row_bind::RowClause::ANY,
            )
        })
        .is_ok_and(|b| b.reads(cid))
}
