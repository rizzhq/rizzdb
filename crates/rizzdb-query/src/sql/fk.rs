//! Foreign-key DDL validation, DDL dependency guards, and transactional MVCC referential
//! integrity enforcement (ADR-0056).

use rizzdb_core::{
    ColumnDef, ColumnId, Error, ForeignKeyConstraint, IndexId, Result, Row, TableDef, TableId,
    Value,
};
use rizzdb_sql::utility::ParsedForeignKey;
use rizzdb_txn::Txn;

use super::live_col_ci;

/// Formats the constraint name reported in [`Error::ForeignKeyViolation`], falling back to the
/// PostgreSQL `{table}_{col1}_{col2}_fkey` convention when unnamed.
pub(super) fn fk_display_name(def: &TableDef, fk: &ForeignKeyConstraint) -> String {
    if let Some(name) = &fk.name {
        return name.clone();
    }
    let cols: Vec<&str> = fk
        .columns
        .iter()
        .map(|cid| def.columns[cid.index()].name.as_str())
        .collect();
    format!("{}_{}_fkey", def.name, cols.join("_"))
}

fn sorted_cols(cols: &[ColumnId]) -> Vec<ColumnId> {
    let mut out = cols.to_vec();
    out.sort();
    out
}

/// Validates and resolves all `FOREIGN KEY` clauses of a `CREATE TABLE` statement against the
/// transaction's effective catalog (or the new table itself for self-referencing constraints).
pub(super) fn resolve_create_table_fks(
    ro: &Txn<'_>,
    table_name: &str,
    columns: &[ColumnDef],
    pk_ids: &[ColumnId],
    resolved_uniques: &[(String, Vec<ColumnId>)],
    parsed_fks: &[ParsedForeignKey],
) -> Result<Vec<ForeignKeyConstraint>> {
    if parsed_fks.is_empty() {
        return Ok(Vec::new());
    }
    let pk_sorted = sorted_cols(pk_ids);
    let mut out = Vec::with_capacity(parsed_fks.len());

    for pfk in parsed_fks {
        if pfk.columns.is_empty() {
            return Err(Error::InvalidQuery {
                message: "FOREIGN KEY must reference at least one child column".to_owned(),
            });
        }
        let mut child_cols = Vec::with_capacity(pfk.columns.len());
        for col_name in &pfk.columns {
            let pos = columns
                .iter()
                .position(|c| c.name == *col_name)
                .ok_or_else(|| Error::UnknownColumnName {
                    name: col_name.clone(),
                })?;
            let cid = ColumnId::new(u16::try_from(pos).map_err(|_| Error::InvalidSchema {
                message: format!("table {table_name:?} has too many columns"),
            })?);
            if child_cols.contains(&cid) {
                return Err(Error::InvalidQuery {
                    message: format!("column {col_name:?} specified more than once in FOREIGN KEY"),
                });
            }
            child_cols.push(cid);
        }

        let (tbl_sch, _) = rizzdb_core::split_schema_name(table_name);
        let parent_canonical_if_same_schema = if pfk.parent_table.contains('.') {
            let (ps, pb) = rizzdb_core::split_schema_name(&pfk.parent_table);
            rizzdb_core::make_schema_key(ps, pb)
        } else {
            rizzdb_core::make_schema_key(tbl_sch, &pfk.parent_table)
        };
        let is_self_ref = pfk.parent_table.eq_ignore_ascii_case(table_name)
            || parent_canonical_if_same_schema.eq_ignore_ascii_case(table_name);
        let (parent_table, parent_cols, parent_types) = if is_self_ref {
            let pcols = match &pfk.parent_columns {
                None => {
                    if pk_ids.is_empty() {
                        return Err(Error::InvalidQuery {
                            message: format!(
                                "there is no primary key for referenced table {table_name:?}"
                            ),
                        });
                    }
                    pk_ids.to_vec()
                }
                Some(names) => {
                    if names.is_empty() {
                        return Err(Error::InvalidQuery {
                            message: "FOREIGN KEY REFERENCES column list cannot be empty"
                                .to_owned(),
                        });
                    }
                    let mut ids = Vec::with_capacity(names.len());
                    for pname in names {
                        let pos =
                            columns
                                .iter()
                                .position(|c| c.name == *pname)
                                .ok_or_else(|| Error::UnknownColumnName {
                                    name: pname.clone(),
                                })?;
                        let cid = ColumnId::new(u16::try_from(pos).map_err(|_| {
                            Error::InvalidSchema {
                                message: format!("table {table_name:?} has too many columns"),
                            }
                        })?);
                        if ids.contains(&cid) {
                            return Err(Error::InvalidQuery {
                                message: format!(
                                    "referenced column {pname:?} specified more than once in FOREIGN KEY"
                                ),
                            });
                        }
                        ids.push(cid);
                    }
                    ids
                }
            };
            let p_sorted = sorted_cols(&pcols);
            let matches_unique = (!pk_sorted.is_empty() && p_sorted == pk_sorted)
                || resolved_uniques
                    .iter()
                    .any(|(_, ucols)| sorted_cols(ucols) == p_sorted);
            if !matches_unique {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "there is no unique constraint matching given keys for referenced table {:?}",
                        table_name
                    ),
                });
            }
            let ptypes = pcols
                .iter()
                .map(|cid| columns[cid.index()].data_type)
                .collect::<Vec<_>>();
            (ForeignKeyConstraint::SELF_TABLE_SENTINEL, pcols, ptypes)
        } else {
            let parent_tid = super::ddl::resolve_table(ro, &pfk.parent_table)?;
            let parent_def = ro.table_def(parent_tid)?;
            let pcols = match &pfk.parent_columns {
                None => {
                    if !parent_def.has_primary_key() {
                        return Err(Error::InvalidQuery {
                            message: format!(
                                "there is no primary key for referenced table {:?}",
                                parent_def.name
                            ),
                        });
                    }
                    parent_def.primary_key.clone()
                }
                Some(names) => {
                    if names.is_empty() {
                        return Err(Error::InvalidQuery {
                            message: "FOREIGN KEY REFERENCES column list cannot be empty"
                                .to_owned(),
                        });
                    }
                    let mut ids = Vec::with_capacity(names.len());
                    for pname in names {
                        let cid = live_col_ci(&parent_def, pname).ok_or_else(|| {
                            Error::UnknownColumnName {
                                name: pname.clone(),
                            }
                        })?;
                        if ids.contains(&cid) {
                            return Err(Error::InvalidQuery {
                                message: format!(
                                    "referenced column {pname:?} specified more than once in FOREIGN KEY"
                                ),
                            });
                        }
                        ids.push(cid);
                    }
                    ids
                }
            };
            let p_sorted = sorted_cols(&pcols);
            let parent_pk_sorted = sorted_cols(&parent_def.primary_key);
            let matches_unique = (!parent_pk_sorted.is_empty() && p_sorted == parent_pk_sorted)
                || ro
                    .ready_unique_indexes_of(parent_tid)
                    .iter()
                    .any(|ix| sorted_cols(&ix.columns()) == p_sorted);
            if !matches_unique {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "there is no unique constraint matching given keys for referenced table {:?}",
                        parent_def.name
                    ),
                });
            }
            let ptypes = pcols
                .iter()
                .map(|cid| parent_def.columns[cid.index()].data_type)
                .collect::<Vec<_>>();
            (parent_tid, pcols, ptypes)
        };

        if child_cols.len() != parent_cols.len() {
            return Err(Error::InvalidQuery {
                message: format!(
                    "FOREIGN KEY column count ({}) does not match referenced column count ({})",
                    child_cols.len(),
                    parent_cols.len()
                ),
            });
        }
        for (&ccid, &ptype) in child_cols.iter().zip(&parent_types) {
            let ctype = columns[ccid.index()].data_type;
            if ctype != ptype && !(ctype.is_integer() && ptype.is_integer()) {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "FOREIGN KEY column {:?} type {:?} does not match referenced column type {:?}",
                        columns[ccid.index()].name,
                        ctype,
                        ptype
                    ),
                });
            }
        }

        out.push(ForeignKeyConstraint {
            name: pfk.name.clone(),
            columns: child_cols,
            parent_table,
            parent_columns: parent_cols,
            on_delete: pfk.on_delete,
            on_update: pfk.on_update,
        });
    }
    Ok(out)
}

/// Rejects `DROP TABLE` / `TRUNCATE` when another live table references `table_id`.
pub(super) fn check_no_external_fk_dependents(txn: &Txn<'_>, table_id: TableId) -> Result<()> {
    for other in txn.live_tables() {
        if other.id == table_id {
            continue;
        }
        for fk in &other.constraints.foreign_keys {
            if fk.parent_table == table_id {
                return Err(Error::ForeignKeyViolation {
                    table: other.name.clone(),
                    constraint: fk_display_name(&other, fk),
                });
            }
        }
    }
    Ok(())
}

/// Rejects `ALTER TABLE ... DROP COLUMN` when any live foreign key (own or external) depends on
/// `(table_id, cid)`.
pub(super) fn check_drop_column_fks(
    txn: &Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    cid: ColumnId,
) -> Result<()> {
    for fk in &def.constraints.foreign_keys {
        if fk.columns.contains(&cid)
            || (fk.parent_table == table_id && fk.parent_columns.contains(&cid))
        {
            return Err(Error::ForeignKeyViolation {
                table: def.name.clone(),
                constraint: fk_display_name(def, fk),
            });
        }
    }
    for other in txn.live_tables() {
        if other.id == table_id {
            continue;
        }
        for fk in &other.constraints.foreign_keys {
            if fk.parent_table == table_id && fk.parent_columns.contains(&cid) {
                return Err(Error::ForeignKeyViolation {
                    table: other.name.clone(),
                    constraint: fk_display_name(&other, fk),
                });
            }
        }
    }
    Ok(())
}

/// Rejects `DROP INDEX` when the dropped unique index is the sole unique backing for a live
/// foreign key.
pub(super) fn check_drop_index_fks(txn: &Txn<'_>, idx_id: IndexId) -> Result<()> {
    let tables = txn.live_tables();
    let mut found = None;
    for t in &tables {
        for ix in txn.indexes_of(t.id) {
            if ix.id == idx_id {
                found = Some((t.clone(), ix));
                break;
            }
        }
        if found.is_some() {
            break;
        }
    }
    let Some((parent_def, idx)) = found else {
        return Ok(());
    };
    if !idx.is_unique() {
        return Ok(());
    }
    let target_sorted = sorted_cols(&idx.columns());
    if parent_def.has_primary_key() && sorted_cols(&parent_def.primary_key) == target_sorted {
        return Ok(());
    }
    let other_unique_exists = txn
        .ready_unique_indexes_of(parent_def.id)
        .iter()
        .any(|other| other.id != idx_id && sorted_cols(&other.columns()) == target_sorted);
    if other_unique_exists {
        return Ok(());
    }
    for t in &tables {
        for fk in &t.constraints.foreign_keys {
            if fk.parent_table == parent_def.id && sorted_cols(&fk.parent_columns) == target_sorted
            {
                return Err(Error::ForeignKeyViolation {
                    table: t.name.clone(),
                    constraint: fk_display_name(t, fk),
                });
            }
        }
    }
    Ok(())
}

fn parent_key_exists(
    txn: &mut Txn<'_>,
    parent_table: TableId,
    parent_columns: &[ColumnId],
    vals: &[Value],
) -> Result<bool> {
    let parent_def = txn.table_def(parent_table)?;
    let mut coerced = Vec::with_capacity(vals.len());
    for (&pcid, val) in parent_columns.iter().zip(vals) {
        let pty = parent_def.columns[pcid.index()].data_type;
        match val.clone().coerce_numeric_literal(pty) {
            Ok(v) if pty.admits(&v) => coerced.push(v),
            _ => return Ok(false),
        }
    }
    // Fast path 1: referenced columns match the parent's PRIMARY KEY (in any permutation).
    if parent_def.has_primary_key() && parent_columns.len() == parent_def.primary_key.len() {
        let mut pk_vals = Vec::with_capacity(parent_def.primary_key.len());
        let mut all_matched = true;
        for &pk_col in &parent_def.primary_key {
            if let Some(pos) = parent_columns.iter().position(|&c| c == pk_col) {
                pk_vals.push(coerced[pos].clone());
            } else {
                all_matched = false;
                break;
            }
        }
        if all_matched {
            return txn.assert_pk_exists(parent_table, &pk_vals);
        }
    }

    // Fast path 2: referenced columns match an active (non-dropped, non-failed) UNIQUE ordered
    // index on the parent table.
    let target_sorted = sorted_cols(parent_columns);
    if let Some(ix) = txn
        .active_unique_indexes_of(parent_table)
        .into_iter()
        .find(|ix| sorted_cols(&ix.columns()) == target_sorted)
    {
        let mut probe_slots = vec![Value::Null; parent_def.columns.len()];
        for (&pcid, val) in parent_columns.iter().zip(&coerced) {
            probe_slots[pcid.index()] = val.clone();
        }
        let probe_row = Row::new(probe_slots);
        return txn.assert_unique_index_exists(parent_table, ix.id, &probe_row);
    }

    // Never fall through to an untracked scan that skips `Txn::key_refs` coordination: every
    // valid foreign key must be backed by the parent's primary key or an active unique index.
    Err(Error::SchemaChanged {
        table: parent_table,
    })
}

/// Validates all outgoing `FOREIGN KEY` constraints on `row` against `txn`'s MVCC snapshot
/// using SQL `MATCH SIMPLE` semantics (if any child FK column is `NULL`, the constraint passes)
/// and registers parent-key existence dependencies on `txn` for commit-time coordination (ADR-0017).
pub fn check_row_foreign_keys(txn: &mut Txn<'_>, def: &TableDef, row: &Row) -> Result<()> {
    if def.constraints.foreign_keys.is_empty() {
        return Ok(());
    }
    for fk in &def.constraints.foreign_keys {
        let mut vals = Vec::with_capacity(fk.columns.len());
        let mut has_null = false;
        for &cid in &fk.columns {
            let v = row.slot(def, cid);
            if matches!(v, Value::Null) {
                has_null = true;
                break;
            }
            vals.push(v.clone());
        }
        if has_null {
            continue;
        }
        if !parent_key_exists(txn, fk.parent_table, &fk.parent_columns, &vals)? {
            return Err(Error::ForeignKeyViolation {
                table: def.name.clone(),
                constraint: fk_display_name(def, fk),
            });
        }
    }
    Ok(())
}
