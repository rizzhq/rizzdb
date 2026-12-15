//! Foreign-key DDL validation, DDL dependency guards, and transactional MVCC referential
//! integrity enforcement (ADR-0056).

use rizzdb_core::{
    ColumnDef, ColumnId, Error, ForeignKeyAction, ForeignKeyConstraint, IndexId, Result, Row,
    RowId, TableDef, TableId, Value,
};
use rizzdb_sql::ast::ParsedForeignKey;
use rizzdb_txn::Txn;

use super::{CompiledTableConstraints, live_col_ci};

/// Upper bound on recursive `ON DELETE`/`ON UPDATE` foreign-key cascades to prevent runaway
/// cyclic graphs from overflowing the stack.
const MAX_FK_CASCADE_DEPTH: usize = 64;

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

        let is_self_ref = pfk.parent_table == table_name;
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
            let parent_tid = ro.table(&pfk.parent_table)?;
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
            if ctype != ptype {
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

/// Checks whether any live table in `txn`'s snapshot has a foreign key referencing `parent_table`.
pub(super) fn has_referencing_fks(txn: &Txn<'_>, parent_table: TableId) -> bool {
    txn.live_tables().iter().any(|t| {
        t.constraints
            .foreign_keys
            .iter()
            .any(|fk| fk.parent_table == parent_table)
    })
}

/// Checks whether any live table in `txn`'s snapshot has a foreign key referencing any column in
/// `updated_cols` of `parent_table`.
pub(super) fn has_referencing_fks_on_cols(
    txn: &Txn<'_>,
    parent_table: TableId,
    updated_cols: &[ColumnId],
) -> bool {
    txn.live_tables().iter().any(|t| {
        t.constraints.foreign_keys.iter().any(|fk| {
            fk.parent_table == parent_table
                && fk.parent_columns.iter().any(|c| updated_cols.contains(c))
        })
    })
}

fn referencing_fks(txn: &Txn<'_>, parent_table: TableId) -> Vec<(TableDef, ForeignKeyConstraint)> {
    let mut out = Vec::new();
    for t in txn.live_tables() {
        for fk in &t.constraints.foreign_keys {
            if fk.parent_table == parent_table {
                out.push((t.clone(), fk.clone()));
            }
        }
    }
    out
}

fn parent_key_exists(
    txn: &mut Txn<'_>,
    parent_table: TableId,
    parent_columns: &[ColumnId],
    vals: &[Value],
) -> Result<bool> {
    let parent_def = txn.table_def(parent_table)?;
    // Fast path 1: referenced columns match the parent's PRIMARY KEY (in any permutation).
    if parent_def.has_primary_key() && parent_columns.len() == parent_def.primary_key.len() {
        let mut pk_vals = Vec::with_capacity(parent_def.primary_key.len());
        let mut all_matched = true;
        for &pk_col in &parent_def.primary_key {
            if let Some(pos) = parent_columns.iter().position(|&c| c == pk_col) {
                pk_vals.push(vals[pos].clone());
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
        for (&pcid, val) in parent_columns.iter().zip(vals) {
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

fn extract_tuple(def: &TableDef, row: &Row, cols: &[ColumnId]) -> Option<Vec<Value>> {
    let mut vals = Vec::with_capacity(cols.len());
    for &cid in cols {
        let v = row.slot(def, cid);
        if matches!(v, Value::Null) {
            return None;
        }
        vals.push(v.clone());
    }
    Some(vals)
}

fn find_matching_children(
    txn: &Txn<'_>,
    child_def: &TableDef,
    fk: &ForeignKeyConstraint,
    parent_keys: &[Vec<Value>],
    stop_after_first: bool,
) -> Result<Vec<(RowId, Row, usize)>> {
    if parent_keys.is_empty() {
        return Ok(Vec::new());
    }
    let key_lookup: std::collections::HashMap<&[Value], usize> = parent_keys
        .iter()
        .enumerate()
        .map(|(idx, pk)| (pk.as_slice(), idx))
        .collect();
    let mut matches = Vec::new();
    txn.scan_chunks(child_def.id, |chunk| {
        for (rid, row) in chunk {
            crate::budget::check_cancel()?;
            let Some(child_vals) = extract_tuple(child_def, &row, &fk.columns) else {
                continue;
            };
            if let Some(&key_idx) = key_lookup.get(child_vals.as_slice()) {
                crate::budget::charge_checked(
                    crate::budget::row_values_bytes(row.values())
                        .saturating_add(std::mem::size_of::<(RowId, Row, usize)>()),
                )?;
                matches.push((rid, row, key_idx));
                if stop_after_first {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    })?;
    Ok(matches)
}

/// Enforces `ON DELETE` referential actions (`RESTRICT`, `CASCADE`, `SET NULL`) for parent rows
/// already deleted from `parent_table` in `txn`.
pub(super) fn enforce_parent_delete(
    txn: &mut Txn<'_>,
    parent_table: TableId,
    parent_def: &TableDef,
    deleted_rows: &[Row],
    depth: usize,
) -> Result<()> {
    if deleted_rows.is_empty() {
        return Ok(());
    }
    if depth > MAX_FK_CASCADE_DEPTH {
        return Err(Error::InvalidQuery {
            message: format!("foreign key cascade depth exceeded limit ({MAX_FK_CASCADE_DEPTH})"),
        });
    }
    let refs = referencing_fks(txn, parent_table);
    if refs.is_empty() {
        return Ok(());
    }

    let mut deferred_fk_checks: Vec<(TableDef, Vec<RowId>)> = Vec::new();
    for (child_def, fk) in refs {
        let mut deleted_keys: Vec<Vec<Value>> = Vec::new();
        let mut seen_keys: std::collections::HashSet<Vec<Value>> = std::collections::HashSet::new();
        for prow in deleted_rows {
            crate::budget::check_cancel()?;
            if let Some(vals) = extract_tuple(parent_def, prow, &fk.parent_columns)
                && seen_keys.insert(vals.clone())
            {
                crate::budget::charge_checked(
                    crate::budget::row_values_bytes(&vals).saturating_mul(2),
                )?;
                deleted_keys.push(vals);
            }
        }
        drop(seen_keys);
        if deleted_keys.is_empty() {
            continue;
        }
        let stop_after_first = matches!(
            fk.on_delete,
            ForeignKeyAction::Restrict | ForeignKeyAction::NoAction
        );
        let matching =
            find_matching_children(txn, &child_def, &fk, &deleted_keys, stop_after_first)?;
        if matching.is_empty() {
            continue;
        }
        match fk.on_delete {
            ForeignKeyAction::Restrict => {
                return Err(Error::RestrictViolation {
                    table: child_def.name.clone(),
                    constraint: fk_display_name(&child_def, &fk),
                });
            }
            ForeignKeyAction::NoAction => {
                return Err(Error::ForeignKeyViolation {
                    table: child_def.name.clone(),
                    constraint: fk_display_name(&child_def, &fk),
                });
            }
            ForeignKeyAction::Cascade => {
                let del_ids: Vec<RowId> = matching.iter().map(|(rid, _, _)| *rid).collect();
                let child_rows: Vec<Row> = matching.into_iter().map(|(_, row, _)| row).collect();
                if del_ids.len() == 1 {
                    txn.delete(child_def.id, del_ids[0])?;
                } else {
                    txn.delete_batch(child_def.id, &del_ids)?;
                }
                enforce_parent_delete(txn, child_def.id, &child_def, &child_rows, depth + 1)?;
            }
            ForeignKeyAction::SetNull => {
                let child_compiled = CompiledTableConstraints::compile(&child_def)?;
                let mut changed_pairs: Vec<(Row, Row)> = Vec::with_capacity(matching.len());
                let mut updated_rids: Vec<RowId> = Vec::with_capacity(matching.len());
                for (rid, old_row, _) in matching {
                    crate::budget::check_cancel()?;
                    let mut values: Vec<Value> = (0..child_def.columns.len())
                        .map(|i| {
                            old_row
                                .slot(&child_def, ColumnId::new(u16::try_from(i).expect("fits")))
                                .clone()
                        })
                        .collect();
                    for &ccid in &fk.columns {
                        values[ccid.index()] = Value::Null;
                    }
                    child_def.apply_type_bounds(&mut values)?;
                    let new_row = Row::new(values);
                    child_compiled.check_row(&child_def, &new_row)?;
                    crate::budget::charge_checked(crate::budget::row_values_bytes(
                        new_row.values(),
                    ))?;
                    txn.update(child_def.id, rid, new_row.clone())?;
                    updated_rids.push(rid);
                    changed_pairs.push((old_row, new_row));
                }
                enforce_parent_update(txn, child_def.id, &child_def, &changed_pairs, depth + 1)?;
                deferred_fk_checks.push((child_def, updated_rids));
            }
        }
    }
    for (child_def, rids) in deferred_fk_checks {
        for rid in rids {
            crate::budget::check_cancel()?;
            if let Some(cur) = txn.get(child_def.id, rid)? {
                check_row_foreign_keys(txn, &child_def, &cur)?;
            }
        }
    }
    Ok(())
}

/// Enforces `ON UPDATE` referential actions (`RESTRICT`, `CASCADE`, `SET NULL`) for parent rows
/// updated in `parent_table` in `txn`.
pub(super) fn enforce_parent_update(
    txn: &mut Txn<'_>,
    parent_table: TableId,
    parent_def: &TableDef,
    changed_rows: &[(Row, Row)],
    depth: usize,
) -> Result<()> {
    if changed_rows.is_empty() {
        return Ok(());
    }
    if depth > MAX_FK_CASCADE_DEPTH {
        return Err(Error::InvalidQuery {
            message: format!("foreign key cascade depth exceeded limit ({MAX_FK_CASCADE_DEPTH})"),
        });
    }
    let refs = referencing_fks(txn, parent_table);
    if refs.is_empty() {
        return Ok(());
    }

    let mut deferred_fk_checks: Vec<(TableDef, Vec<RowId>)> = Vec::new();
    for (child_def, fk) in refs {
        let mut key_changes: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
        for (old_row, new_row) in changed_rows {
            crate::budget::check_cancel()?;
            let Some(old_vals) = extract_tuple(parent_def, old_row, &fk.parent_columns) else {
                continue;
            };
            let new_vals: Vec<Value> = fk
                .parent_columns
                .iter()
                .map(|&pcid| new_row.slot(parent_def, pcid).clone())
                .collect();
            if old_vals != new_vals {
                // `NO ACTION` is checked against statement-end parent keys, so a key swap that
                // leaves `old_vals` owned by another surviving parent row is permitted. By
                // contrast `RESTRICT`, `CASCADE`, and `SET NULL` apply to every changed parent
                // key even when another row simultaneously takes over `old_vals`.
                if fk.on_update == ForeignKeyAction::NoAction
                    && parent_key_exists(txn, parent_table, &fk.parent_columns, &old_vals)?
                {
                    continue;
                }
                crate::budget::charge_checked(
                    crate::budget::row_values_bytes(&old_vals)
                        .saturating_add(crate::budget::row_values_bytes(&new_vals)),
                )?;
                key_changes.push((old_vals, new_vals));
            }
        }
        if key_changes.is_empty() {
            continue;
        }
        let old_keys: Vec<Vec<Value>> = key_changes.iter().map(|(o, _)| o.clone()).collect();
        let stop_after_first = matches!(
            fk.on_update,
            ForeignKeyAction::Restrict | ForeignKeyAction::NoAction
        );
        let matching = find_matching_children(txn, &child_def, &fk, &old_keys, stop_after_first)?;
        if matching.is_empty() {
            continue;
        }
        match fk.on_update {
            ForeignKeyAction::Restrict => {
                return Err(Error::RestrictViolation {
                    table: child_def.name.clone(),
                    constraint: fk_display_name(&child_def, &fk),
                });
            }
            ForeignKeyAction::NoAction => {
                return Err(Error::ForeignKeyViolation {
                    table: child_def.name.clone(),
                    constraint: fk_display_name(&child_def, &fk),
                });
            }
            ForeignKeyAction::Cascade | ForeignKeyAction::SetNull => {
                let child_compiled = CompiledTableConstraints::compile(&child_def)?;
                let mut child_changes: Vec<(Row, Row)> = Vec::with_capacity(matching.len());
                let mut updated_rids: Vec<RowId> = Vec::with_capacity(matching.len());
                for (rid, old_child, key_idx) in matching {
                    crate::budget::check_cancel()?;
                    let mut values: Vec<Value> = (0..child_def.columns.len())
                        .map(|i| {
                            old_child
                                .slot(&child_def, ColumnId::new(u16::try_from(i).expect("fits")))
                                .clone()
                        })
                        .collect();
                    if fk.on_update == ForeignKeyAction::Cascade {
                        let new_parent_vals = &key_changes[key_idx].1;
                        for (&ccid, v) in fk.columns.iter().zip(new_parent_vals) {
                            let target_dt = child_def.columns[ccid.index()].data_type;
                            values[ccid.index()] = v.clone().coerce_numeric_literal(target_dt)?;
                        }
                    } else {
                        for &ccid in &fk.columns {
                            values[ccid.index()] = Value::Null;
                        }
                    }
                    child_def.apply_type_bounds(&mut values)?;
                    let new_child = Row::new(values);
                    child_compiled.check_row(&child_def, &new_child)?;
                    crate::budget::charge_checked(crate::budget::row_values_bytes(
                        new_child.values(),
                    ))?;
                    txn.update(child_def.id, rid, new_child.clone())?;
                    updated_rids.push(rid);
                    child_changes.push((old_child, new_child));
                }
                enforce_parent_update(txn, child_def.id, &child_def, &child_changes, depth + 1)?;
                deferred_fk_checks.push((child_def, updated_rids));
            }
        }
    }
    for (child_def, rids) in deferred_fk_checks {
        for rid in rids {
            crate::budget::check_cancel()?;
            if let Some(cur) = txn.get(child_def.id, rid)? {
                check_row_foreign_keys(txn, &child_def, &cur)?;
            }
        }
    }
    Ok(())
}
