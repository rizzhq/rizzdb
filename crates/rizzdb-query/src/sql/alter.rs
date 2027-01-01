//! Migration-grade transactional `ALTER TABLE` execution (`docs/internals/mvcc-and-transactions.md`).
//!
//! Dispatches in-place metadata alterations (`RENAME TO`, `SET/DROP DEFAULT`, `ADD/DROP/RENAME/
//! VALIDATE CONSTRAINT`) directly onto `Txn` catalog operations, and routes schema-shape /
//! storage-layout changes (`SET/DROP NOT NULL`, `ALTER COLUMN TYPE`, `ADD/DROP PRIMARY KEY`,
//! and backfilled `ADD COLUMN`) through atomic `Txn::rewrite_table`.

use std::collections::BTreeMap;

use rizzdb_core::{
    CastTarget, CheckConstraint, ColumnDef, ColumnId, ColumnTypeBound, DataType, Error,
    ForeignKeyConstraint, FxMap, IndexKind, QueryErrorKind, Result, Row, SchemaChange,
    SchemaErrorKind, TableConstraints, TableDef, TableId, Value,
};
use rizzdb_exec::{check_row_foreign_keys, fk_display_name};
use rizzdb_sql::utility::{AlterAddColumn, AlterTableOp, ParsedForeignKey};
use rizzdb_sql::{ColumnBinding, ScopeId, SlotId, TypedExpr};
use rizzdb_txn::Txn;

use super::catalog_funcs::snapshot_funcs;
use super::constraints::{
    CompiledTableConstraints, check_drop_column_fks, check_drop_index_fks, validate_default_expr,
    validate_table_checks,
};
use super::ddl::{build_sequence_def, check_reads_column, resolve_table};
use super::live_col_ci;
use super::pg_catalog::{
    CatalogFnSnapshot, constraint_name_matches_stored, find_unique_constraint_index,
};
use super::row_expr::{RowClause, RowEval, RowExpr, RowScope};

const CHECK_CLAUSE: RowClause<'static> = RowClause {
    place: "in CHECK constraint",
    params: false,
    subqueries: false,
};
const DEFAULT_CLAUSE: RowClause<'static> = RowClause {
    place: "in DEFAULT expression",
    params: false,
    subqueries: false,
};
const USING_CLAUSE: RowClause<'static> = RowClause {
    place: "in ALTER COLUMN USING expression",
    params: false,
    subqueries: false,
};

fn sorted_cols(cols: &[ColumnId]) -> Vec<ColumnId> {
    let mut out = cols.to_vec();
    out.sort();
    out
}

/// Executes an ordered list of `ALTER TABLE` actions atomically inside the caller's statement
/// savepoint, re-resolving the table definition after each action (since table rewrites allocate a
/// replacement [`TableId`]).
pub(super) fn exec_alter_table_in_txn(
    txn: &mut Txn<'_>,
    table: &str,
    if_exists: bool,
    ops: &[AlterTableOp],
) -> Result<()> {
    let mut table_id = match resolve_table(txn, table) {
        Ok(id) => id,
        Err(Error::UnknownTableName { .. }) if if_exists => return Ok(()),
        Err(e) => return Err(e),
    };
    for op in ops {
        table_id = exec_alter_op(txn, table_id, op)?;
    }
    Ok(())
}

fn exec_alter_op(txn: &mut Txn<'_>, table_id: TableId, op: &AlterTableOp) -> Result<TableId> {
    let def = txn.table_def(table_id)?;
    match op {
        AlterTableOp::RenameTable { new_name } => {
            let (schema, _) = rizzdb_core::split_schema_name(&def.name);
            let canonical = rizzdb_core::make_schema_key(schema, new_name);
            if !canonical.eq_ignore_ascii_case(&def.name)
                && (txn.table(&canonical).is_ok()
                    || txn.view(&canonical).is_some()
                    || txn.sequence_def(&canonical).is_some())
            {
                return Err(Error::TableExists { name: canonical });
            }
            txn.rename_table(table_id, &canonical)?;
            Ok(table_id)
        }
        AlterTableOp::RenameColumn { old_name, new_name } => {
            let cid = live_col_ci(&def, old_name).ok_or_else(|| Error::UnknownColumnName {
                name: old_name.clone(),
            })?;
            let preview = def.evolve(
                &SchemaChange::RenameColumn {
                    column: cid,
                    name: new_name.clone(),
                },
                rizzdb_core::Timestamp::new(1),
                1,
            )?;
            let cat = crate::reader::ReaderCatalog(&*txn);
            validate_table_checks(&cat, &preview)?;
            txn.rename_column(table_id, cid, new_name)?;
            Ok(table_id)
        }
        AlterTableOp::DropColumn {
            if_exists,
            name,
            cascade,
        } => {
            let Some(cid) = live_col_ci(&def, name) else {
                if *if_exists {
                    return Ok(table_id);
                }
                return Err(Error::UnknownColumnName { name: name.clone() });
            };
            let col_name = def.columns[cid.index()].name.clone();
            let cat = crate::reader::ReaderCatalog(&*txn);
            let dep_checks: Vec<String> = def
                .constraints
                .checks
                .iter()
                .enumerate()
                .filter(|(_, chk)| check_reads_column(&cat, &def, &chk.expr, cid))
                .map(|(i, _)| def.effective_check_name(i))
                .collect();
            if !dep_checks.is_empty() {
                if *cascade {
                    for cname in dep_checks.into_iter().rev() {
                        txn.drop_check_constraint(table_id, &cname)?;
                    }
                } else {
                    return Err(Error::DependentObjectsStillExist {
                        message: format!(
                            "cannot drop column {col_name:?} because a CHECK constraint depends on it"
                        ),
                    });
                }
            }
            if *cascade {
                drop_column_dependent_fks(txn, table_id, cid)?;
                super::alter_index::drop_column_dependent_indexes(txn, table_id, cid)?;
            } else {
                let fresh_def = txn.table_def(table_id)?;
                check_drop_column_fks(txn, table_id, &fresh_def, cid)?;
            }
            txn.drop_column_with_options(table_id, cid, *cascade)?;
            Ok(table_id)
        }
        AlterTableOp::AddColumn(add) => exec_add_column(txn, table_id, &def, add),
        AlterTableOp::AlterColumnSetDefault { name, expr } => {
            let cid = live_col_ci(&def, name)
                .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
            ensure_not_identity(txn, &def, cid, "SET DEFAULT")?;
            let stmt = txn.statement();
            let cat = crate::reader::ReaderCatalog(&*txn);
            validate_default_expr(
                &cat,
                &def.columns[cid.index()],
                def.constraints.type_bounds.get(&cid).copied(),
                expr,
                stmt.get(),
            )?;
            txn.set_column_default(table_id, cid, expr.clone())?;
            Ok(table_id)
        }
        AlterTableOp::AlterColumnDropDefault { name } => {
            let cid = live_col_ci(&def, name)
                .ok_or_else(|| Error::UnknownColumnName { name: name.clone() })?;
            ensure_not_identity(txn, &def, cid, "DROP DEFAULT")?;
            txn.drop_column_default(table_id, cid)?;
            Ok(table_id)
        }
        AlterTableOp::AlterColumnSetNotNull { name } => {
            exec_set_not_null(txn, table_id, &def, name)
        }
        AlterTableOp::AlterColumnDropNotNull { name } => {
            exec_drop_not_null(txn, table_id, &def, name)
        }
        AlterTableOp::AlterColumnType {
            name,
            data_type,
            type_bound,
            using_expr,
        } => {
            let resolved_dt = super::enums::resolve_sql_type_name(txn, data_type)?;
            exec_alter_column_type(
                txn,
                table_id,
                &def,
                name,
                resolved_dt,
                *type_bound,
                using_expr.as_deref(),
            )
        }
        AlterTableOp::AddCheck { check } => {
            exec_add_check(txn, table_id, &def, check)?;
            Ok(table_id)
        }
        AlterTableOp::AddUnique { name, columns } => {
            exec_add_unique(txn, table_id, &def, name.as_deref(), columns)?;
            Ok(table_id)
        }
        AlterTableOp::AddPrimaryKey { name, columns } => {
            exec_add_primary_key(txn, table_id, &def, name.as_deref(), columns)
        }
        AlterTableOp::AddForeignKey { fk, validated } => {
            exec_add_foreign_key(txn, table_id, &def, fk, *validated)?;
            Ok(table_id)
        }
        AlterTableOp::ValidateConstraint { name } => {
            exec_validate_constraint(txn, table_id, &def, name)?;
            Ok(table_id)
        }
        AlterTableOp::DropConstraint {
            if_exists,
            name,
            cascade,
        } => exec_drop_constraint(txn, table_id, &def, *if_exists, name, *cascade),
        AlterTableOp::RenameConstraint { old_name, new_name } => {
            exec_rename_constraint(txn, table_id, &def, old_name, new_name)?;
            Ok(table_id)
        }
    }
}

fn ensure_not_identity(txn: &Txn<'_>, def: &TableDef, cid: ColumnId, action: &str) -> Result<()> {
    let col = &def.columns[cid.index()];
    let is_identity = txn
        .live_sequences()
        .into_iter()
        .any(|seq| seq.identity.is_some() && seq.is_owned_by(def.id, cid, &def.name, &col.name));
    if is_identity {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::InvalidDefinition,
            message: format!(
                "column {:?} of relation {:?} is an identity column ({action} not allowed)",
                col.name, def.name
            ),
        });
    }
    Ok(())
}

fn constraint_name_exists(txn: &Txn<'_>, def: &TableDef, name: &str) -> bool {
    for i in 0..def.constraints.checks.len() {
        if def.effective_check_name(i) == name {
            return true;
        }
    }
    for fk in &def.constraints.foreign_keys {
        if def.effective_fk_name(fk) == name || fk_display_name(def, fk) == name {
            return true;
        }
    }
    find_unique_constraint_index(def, &txn.indexes_of(def.id), name, true).is_some()
}

fn collect_live_rows(txn: &Txn<'_>, table_id: TableId) -> Result<Vec<Row>> {
    let stmt = txn.statement();
    let res = stmt.get();
    let mut rows = Vec::new();
    txn.scan_chunks(table_id, |chunk| {
        for (_, row) in chunk {
            res.check_cancel()?;
            rows.push(row);
        }
        Ok(true)
    })?;
    Ok(rows)
}

type CompactedSchema = (
    Vec<ColumnDef>,
    FxMap<ColumnId, ColumnId>,
    Vec<ColumnId>,
    TableConstraints,
);

/// Compacts `def`'s live columns into dense `0..N` slots, returning `(new_columns, slot_map,
/// remapped_pk, remapped_constraints)`.
///
/// Self-referencing foreign keys retain their old `parent_columns` because
/// `Txn::rewrite_table` remaps `parent_columns` through `slot_map` alongside `parent_table`.
fn compact_schema_for_rewrite(def: &TableDef) -> Result<CompactedSchema> {
    let mut new_columns = Vec::new();
    let mut slot_map: FxMap<ColumnId, ColumnId> = FxMap::new();
    for (old_cid, col) in def.live_columns() {
        let new_cid =
            ColumnId::new(
                u16::try_from(new_columns.len()).map_err(|_| Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidDefinition,
                    message: format!("table {:?} has too many columns", def.name),
                })?,
            );
        slot_map.insert(old_cid, new_cid);
        new_columns.push(col.clone());
    }
    let new_pk: Vec<ColumnId> = def
        .primary_key
        .iter()
        .map(|c| *slot_map.get(c).expect("PK column is live"))
        .collect();

    let mut default_exprs = BTreeMap::new();
    for (&old_cid, expr) in &def.constraints.default_exprs {
        if let Some(&new_cid) = slot_map.get(&old_cid) {
            default_exprs.insert(new_cid, expr.clone());
        }
    }
    // Preserve non-null legacy `evolution.defaults` that were not explicitly dropped.
    for (old_cid, _) in def.live_columns() {
        let new_cid = slot_map[&old_cid];
        if let std::collections::btree_map::Entry::Vacant(e) = default_exprs.entry(new_cid) {
            let fallback = def.insert_default_fallback(old_cid);
            if *fallback != Value::Null {
                e.insert(fallback.literal_text());
            }
        }
    }

    let mut type_bounds = BTreeMap::new();
    for (&old_cid, &bound) in &def.constraints.type_bounds {
        if let Some(&new_cid) = slot_map.get(&old_cid) {
            type_bounds.insert(new_cid, bound);
        }
    }

    let foreign_keys: Vec<ForeignKeyConstraint> = def
        .constraints
        .foreign_keys
        .iter()
        .map(|fk| {
            let mut remapped = fk.clone();
            remapped.columns = fk
                .columns
                .iter()
                .map(|c| *slot_map.get(c).expect("FK column is live"))
                .collect();
            remapped
        })
        .collect();

    let constraints = TableConstraints {
        default_exprs,
        checks: def.constraints.checks.clone(),
        foreign_keys,
        type_bounds,
        dropped_defaults: Default::default(),
    };
    Ok((new_columns, slot_map, new_pk, constraints))
}

fn project_live_row(def: &TableDef, row: &Row, live_cids: &[ColumnId]) -> Row {
    let mut vals = Vec::with_capacity(live_cids.len());
    for &cid in live_cids {
        vals.push(row.slot(def, cid).clone());
    }
    Row::new(vals)
}

fn eval_expr_for_column(
    expr_sql: &str,
    bound: &RowExpr,
    dt: DataType,
    type_bound: Option<ColumnTypeBound>,
    res: &dyn rizzdb_core::ctx::Resources,
    catalog_funcs: &rizzdb_exec::ctx::CatalogFuncs,
) -> Result<Value> {
    let raw = if let Ok(Some(v)) = dt.parse_decimal_literal(expr_sql.trim()) {
        v
    } else if let TypedExpr::Literal(Value::Text(s), _) = &bound.expr
        && dt != DataType::Text
    {
        super::enums::parse_text_for_assignment(dt, s, res)?
    } else {
        bound
            .eval_constant_with_catalog(res, catalog_funcs)?
            .coerce_for_assignment_with_enums(dt, res.time_zone(), &|id| res.enum_def(id))?
    };
    if let Some(tb) = type_bound {
        tb.enforce_assignment(raw)
    } else {
        Ok(raw)
    }
}

fn exec_add_column(
    txn: &mut Txn<'_>,
    mut table_id: TableId,
    def: &TableDef,
    add: &AlterAddColumn,
) -> Result<TableId> {
    if live_col_ci(def, &add.column.name).is_some() {
        if add.if_not_exists {
            return Ok(table_id);
        }
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::DuplicateColumn,
            message: format!(
                "column {:?} of relation {:?} already exists",
                add.column.name, def.name
            ),
        });
    }
    let resolved_col = super::enums::resolve_parsed_column(txn, &add.column)?;

    // Create owned sequence for SERIAL / IDENTITY columns before backfilling.
    let mut created_seq_name: Option<String> = None;
    let mut effective_default_sql = add.default_expr.clone();
    if let Some(auto) = &add.auto_sequence {
        let (tbl_schema, tbl_bare) = rizzdb_core::split_schema_name(&def.name);
        let base_bare = format!("{tbl_bare}_{}_seq", auto.column);
        let mut cand_bare = base_bare.clone();
        let mut cand_key = rizzdb_core::make_schema_key(tbl_schema, &cand_bare);
        let mut suffix = 1usize;
        while txn.sequence_def(&cand_key).is_some()
            || txn.table(&cand_key).is_ok()
            || txn.view(&cand_key).is_some()
        {
            cand_bare = format!("{base_bare}_{suffix}");
            cand_key = rizzdb_core::make_schema_key(tbl_schema, &cand_bare);
            suffix += 1;
        }
        let seq_def = build_sequence_def(
            txn,
            cand_key.clone(),
            auto.data_type,
            &auto.options,
            Some((def.name.clone(), auto.column.clone())),
            auto.identity,
        )?;
        let _ = txn.create_sequence(seq_def, false)?;
        let quoted_seq = rizzdb_core::quote_qualified_ident_if_needed(tbl_schema, &cand_bare);
        effective_default_sql = Some(format!(
            "nextval('{}'::regclass)",
            quoted_seq.replace('\'', "''")
        ));
        created_seq_name = Some(cand_key);
    }

    let stmt = txn.statement();
    let res = stmt.get();
    if let Some(expr_sql) = &effective_default_sql {
        let cat = crate::reader::ReaderCatalog(&*txn);
        validate_default_expr(&cat, &resolved_col, add.type_bound, expr_sql, res)?;
    }

    let existing_rows = collect_live_rows(txn, table_id)?;
    let new_col_cid: ColumnId;

    if existing_rows.is_empty() {
        // Fast metadata-only path for empty tables: storage backfill value is never read for
        // non-existent rows, while `default_exprs` stores the real SQL default for new inserts.
        let storage_default = if let Some(expr_sql) = &add.default_expr {
            let cat = crate::reader::ReaderCatalog(&*txn);
            let bound =
                RowExpr::bind_sql_with_catalog(&cat, expr_sql, RowScope::Constant, DEFAULT_CLAUSE)?;
            if rizzdb_exec::expr_calls_any(&bound.expr, &rizzdb_exec::funcs::CATALOG_FUNCTIONS) {
                if resolved_col.nullable {
                    Value::Null
                } else {
                    resolved_col.data_type.sample_value()
                }
            } else {
                let snap = CatalogFnSnapshot::of(&*txn);
                let cf = snapshot_funcs(snap);
                eval_expr_for_column(
                    expr_sql,
                    &bound,
                    resolved_col.data_type,
                    add.type_bound,
                    res,
                    cf.as_ref(),
                )?
            }
        } else if resolved_col.nullable {
            Value::Null
        } else {
            // Empty table with `NOT NULL` column (with or without SERIAL/IDENTITY): storage needs
            // a valid non-null slot value for `Column` schema validation, while `dropped_defaults`
            // / `default_exprs` controls INSERT defaults.
            resolved_col.data_type.sample_value()
        };
        new_col_cid = txn.add_column_with_bound(
            table_id,
            resolved_col.clone(),
            storage_default,
            add.type_bound,
        )?;
        if let Some(expr_sql) = effective_default_sql {
            txn.set_column_default(table_id, new_col_cid, expr_sql)?;
        } else if !resolved_col.nullable {
            // Clear the synthetic sample_value fallback from `INSERT` defaults so omitting this
            // NOT NULL column on INSERT fails with 23502 rather than inserting the sample value.
            txn.drop_column_default(table_id, new_col_cid)?;
        }
    } else if add.auto_sequence.is_none() && add.default_expr.is_none() {
        if !resolved_col.nullable {
            return Err(Error::NullViolation {
                column: ColumnId::new(u16::try_from(def.columns.len()).unwrap_or(0)),
            });
        }
        new_col_cid =
            txn.add_column_with_bound(table_id, resolved_col.clone(), Value::Null, add.type_bound)?;
    } else {
        // Non-empty table with DEFAULT or SERIAL/IDENTITY: backfill each row via atomic table
        // rewrite so volatile defaults (e.g. `nextval`, `random`, `gen_random_uuid`) and
        // `Column` storage nullability bitmaps stay exact.
        let (mut new_columns, slot_map, new_pk, mut new_constraints) =
            compact_schema_for_rewrite(def)?;
        let live_cids: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
        new_col_cid =
            ColumnId::new(
                u16::try_from(new_columns.len()).map_err(|_| Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidDefinition,
                    message: format!("table {:?} has too many columns", def.name),
                })?,
            );
        new_columns.push(resolved_col.clone());
        if let Some(tb) = add.type_bound {
            new_constraints.type_bounds.insert(new_col_cid, tb);
        }
        if let Some(expr_sql) = &effective_default_sql {
            new_constraints
                .default_exprs
                .insert(new_col_cid, expr_sql.clone());
        }

        let snap = CatalogFnSnapshot::of(&*txn);
        let cf = snapshot_funcs(snap);
        let bound_default = {
            let cat = crate::reader::ReaderCatalog(&*txn);
            effective_default_sql
                .as_deref()
                .map(|sql| {
                    RowExpr::bind_sql_with_catalog(&cat, sql, RowScope::Constant, DEFAULT_CLAUSE)
                })
                .transpose()?
        };

        let mut new_rows = Vec::with_capacity(existing_rows.len());
        for old_row in &existing_rows {
            res.check_cancel()?;
            let mut vals: Vec<Value> = live_cids
                .iter()
                .map(|&cid| old_row.slot(def, cid).clone())
                .collect();
            let col_val = if let (Some(sql), Some(bound)) =
                (effective_default_sql.as_deref(), bound_default.as_ref())
            {
                eval_expr_for_column(
                    sql,
                    bound,
                    resolved_col.data_type,
                    add.type_bound,
                    res,
                    cf.as_ref(),
                )?
            } else {
                Value::Null
            };
            if !resolved_col.nullable && col_val == Value::Null {
                return Err(Error::NullViolation {
                    column: new_col_cid,
                });
            }
            vals.push(col_val);
            new_rows.push(Row::new(vals));
        }

        table_id = txn.rewrite_table(
            table_id,
            new_columns,
            new_pk,
            new_constraints,
            new_rows,
            &slot_map,
            None,
        )?;
    }

    if let Some(seq_name) = created_seq_name
        && let Some(cur) = txn.sequence_def(&seq_name)
    {
        let mut seq = (*cur).clone();
        seq.owned_by_id = Some((table_id, new_col_cid));
        txn.alter_sequence(seq)?;
    }

    // Apply any inline column constraints attached to the newly added column.
    if add.inline_primary_key {
        let fresh = txn.table_def(table_id)?;
        table_id = exec_add_primary_key(
            txn,
            table_id,
            &fresh,
            None,
            std::slice::from_ref(&add.column.name),
        )?;
    }
    for opt_name in &add.inline_uniques {
        let fresh = txn.table_def(table_id)?;
        exec_add_unique(
            txn,
            table_id,
            &fresh,
            opt_name.as_deref(),
            std::slice::from_ref(&add.column.name),
        )?;
    }
    for chk in &add.inline_checks {
        let fresh = txn.table_def(table_id)?;
        exec_add_check(txn, table_id, &fresh, chk)?;
    }
    for fk in &add.inline_foreign_keys {
        let fresh = txn.table_def(table_id)?;
        exec_add_foreign_key(txn, table_id, &fresh, fk, true)?;
    }

    Ok(table_id)
}

fn exec_set_not_null(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    col_name: &str,
) -> Result<TableId> {
    let cid = live_col_ci(def, col_name).ok_or_else(|| Error::UnknownColumnName {
        name: col_name.to_owned(),
    })?;
    if !def.columns[cid.index()].nullable {
        return Ok(table_id);
    }
    let existing_rows = collect_live_rows(txn, table_id)?;
    for row in &existing_rows {
        if *row.slot(def, cid) == Value::Null {
            return Err(Error::NullViolation { column: cid });
        }
    }
    let (mut new_columns, slot_map, new_pk, new_constraints) = compact_schema_for_rewrite(def)?;
    let new_cid = slot_map[&cid];
    new_columns[new_cid.index()].nullable = false;
    let live_cids: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    let new_rows: Vec<Row> = existing_rows
        .iter()
        .map(|r| project_live_row(def, r, &live_cids))
        .collect();
    txn.rewrite_table(
        table_id,
        new_columns,
        new_pk,
        new_constraints,
        new_rows,
        &slot_map,
        None,
    )
}

fn exec_drop_not_null(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    col_name: &str,
) -> Result<TableId> {
    let cid = live_col_ci(def, col_name).ok_or_else(|| Error::UnknownColumnName {
        name: col_name.to_owned(),
    })?;
    if def.primary_key.contains(&cid) {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::InvalidDefinition,
            message: format!(
                "column {:?} is in a primary key",
                def.columns[cid.index()].name
            ),
        });
    }
    if def.columns[cid.index()].nullable {
        return Ok(table_id);
    }
    let existing_rows = collect_live_rows(txn, table_id)?;
    let (mut new_columns, slot_map, new_pk, new_constraints) = compact_schema_for_rewrite(def)?;
    let new_cid = slot_map[&cid];
    new_columns[new_cid.index()].nullable = true;
    let live_cids: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    let new_rows: Vec<Row> = existing_rows
        .iter()
        .map(|r| project_live_row(def, r, &live_cids))
        .collect();
    txn.rewrite_table(
        table_id,
        new_columns,
        new_pk,
        new_constraints,
        new_rows,
        &slot_map,
        None,
    )
}

fn can_alter_type_implicitly(old: DataType, target: DataType) -> bool {
    old.can_alter_type_implicitly(target)
}

fn cast_target_for(dt: DataType, type_bound: Option<ColumnTypeBound>) -> CastTarget {
    if let Some(elem) = dt.array_elem() {
        return CastTarget::Array(Box::new(CastTarget::Scalar {
            data_type: elem,
            bound: None,
        }));
    }
    CastTarget::Scalar {
        data_type: dt,
        bound: type_bound,
    }
}

fn fk_types_compatible(a: DataType, b: DataType) -> bool {
    a == b || (a.is_integer() && b.is_integer())
}

#[allow(clippy::too_many_arguments)]
fn exec_alter_column_type(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    col_name: &str,
    target_type: DataType,
    target_bound: Option<ColumnTypeBound>,
    using_expr: Option<&str>,
) -> Result<TableId> {
    let cid = live_col_ci(def, col_name).ok_or_else(|| Error::UnknownColumnName {
        name: col_name.to_owned(),
    })?;
    let old_col = &def.columns[cid.index()];

    // Reject altering columns referenced by persisted views (PostgreSQL 0A000).
    let dep_views = txn.dependent_views_for_table(table_id, Some(cid));
    if let Some(vname) = dep_views.first() {
        return Err(Error::Unsupported {
            message: format!(
                "cannot alter type of a column used by a view or rule (view {vname:?} depends on column {:?})",
                old_col.name
            ),
        });
    }

    // Verify own and incoming foreign keys remain type-compatible with `target_type`.
    for fk in &def.constraints.foreign_keys {
        for (i, &ccid) in fk.columns.iter().enumerate() {
            if ccid == cid {
                let pdef = txn.table_def(fk.parent_table)?;
                let pcid = fk.parent_columns[i];
                let ptype = if fk.parent_table == table_id && pcid == cid {
                    target_type
                } else {
                    pdef.columns[pcid.index()].data_type
                };
                if !fk_types_compatible(target_type, ptype) {
                    return Err(Error::query_error(
                        QueryErrorKind::DatatypeMismatch,
                        format!(
                            "foreign key constraint {:?} cannot be implemented: incompatible types {target_type:?} and {ptype:?}",
                            def.effective_fk_name(fk)
                        ),
                    ));
                }
            }
        }
    }
    for other in txn.live_tables() {
        if other.id == table_id {
            continue;
        }
        for fk in &other.constraints.foreign_keys {
            if fk.parent_table == table_id {
                for (i, &pcid) in fk.parent_columns.iter().enumerate() {
                    if pcid == cid {
                        let ctype = other.columns[fk.columns[i].index()].data_type;
                        if !fk_types_compatible(ctype, target_type) {
                            return Err(Error::query_error(
                                QueryErrorKind::DatatypeMismatch,
                                format!(
                                    "foreign key constraint {:?} on table {:?} cannot be implemented: incompatible types {ctype:?} and {target_type:?}",
                                    other.effective_fk_name(fk),
                                    other.name
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }

    if using_expr.is_none() && !can_alter_type_implicitly(old_col.data_type, target_type) {
        return Err(Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!(
                "column {:?} cannot be cast automatically to type {target_type:?}; specify a USING expression",
                old_col.name
            ),
        ));
    }

    let stmt = txn.statement();
    let res = stmt.get();

    // Build target schema and validate existing DEFAULT & CHECK expressions against the new type.
    let (mut new_columns, slot_map, new_pk, mut new_constraints) = compact_schema_for_rewrite(def)?;
    let new_cid = slot_map[&cid];
    new_columns[new_cid.index()].data_type = target_type;
    if let Some(tb) = target_bound {
        new_constraints.type_bounds.insert(new_cid, tb);
    } else {
        new_constraints.type_bounds.remove(&new_cid);
    }
    let cat = crate::reader::ReaderCatalog(&*txn);
    if let Some(default_sql) = new_constraints.default_exprs.get(&new_cid) {
        validate_default_expr(
            &cat,
            &new_columns[new_cid.index()],
            target_bound,
            default_sql,
            res,
        )
        .map_err(|e| {
            Error::query_error(
                QueryErrorKind::DatatypeMismatch,
                format!(
                    "default for column {:?} cannot be cast automatically to type {target_type:?}: {e}",
                    old_col.name
                ),
            )
        })?;
    }

    let preview_def = TableDef {
        id: table_id,
        name: def.name.clone(),
        columns: new_columns.clone(),
        primary_key: new_pk.clone(),
        primary_key_index: None,
        storage: def.storage,
        evolution: rizzdb_core::Evolution::default(),
        constraints: new_constraints.clone(),
    };
    validate_table_checks(&cat, &preview_def)?;
    let compiled_checks = CompiledTableConstraints::compile_with_catalog(&cat, &preview_def)?;

    // Convert all live rows via USING expression or implicit cast.
    let existing_rows = collect_live_rows(txn, table_id)?;
    let live_cids: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    let snap = CatalogFnSnapshot::of(&*txn);
    let cf = snapshot_funcs(snap);
    let bound_using = using_expr
        .map(|sql| RowExpr::bind_sql_with_catalog(&cat, sql, RowScope::Table(def), USING_CLAUSE))
        .transpose()?;
    let implicit_cast_expr = TypedExpr::Cast {
        expr: Box::new(TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(0),
            depth: 0,
            data_type: old_col.data_type,
        })),
        target: cast_target_for(target_type, None),
    };

    let mut new_rows = Vec::with_capacity(existing_rows.len());
    for old_row in &existing_rows {
        res.check_cancel()?;
        let converted = if let Some(using_bound) = bound_using.as_ref() {
            let v = using_bound.eval_row_with_catalog(res, def, old_row, cf.as_ref())?;
            let coerced = if v == Value::Null {
                Value::Null
            } else if let Value::Text(s) = &v
                && target_type != DataType::Text
            {
                super::enums::parse_text_for_assignment(target_type, s, res)?
            } else {
                v.coerce_for_assignment_with_enums(target_type, res.time_zone(), &|id| {
                    res.enum_def(id)
                })?
            };
            if let Some(tb) = target_bound {
                tb.enforce_assignment(coerced)?
            } else {
                coerced
            }
        } else {
            let old_val = old_row.slot(def, cid).clone();
            if old_val == Value::Null {
                Value::Null
            } else {
                let cast_val =
                    super::expr_eval::eval_typed_expr(res, &implicit_cast_expr, &[old_val], &[])?;
                if let Some(tb) = target_bound {
                    tb.enforce_assignment(cast_val)?
                } else {
                    cast_val
                }
            }
        };
        if !old_col.nullable && converted == Value::Null {
            return Err(Error::NullViolation { column: cid });
        }
        let mut vals: Vec<Value> = live_cids
            .iter()
            .map(|&c| {
                if c == cid {
                    converted.clone()
                } else {
                    old_row.slot(def, c).clone()
                }
            })
            .collect();
        let row = Row::new(std::mem::take(&mut vals));
        // Validate all validated CHECK constraints against the converted row.
        for (i, chk) in preview_def.constraints.checks.iter().enumerate() {
            if chk.validated {
                validate_single_check_row(&cat, &preview_def, &compiled_checks, i, &row, res)?;
            }
        }
        new_rows.push(row);
    }

    let recompiled_indexes = super::alter_index::recompile_indexes_for_type_change(
        txn,
        table_id,
        def,
        &preview_def,
        cid,
        &slot_map,
    )?;

    txn.rewrite_table_with_recompiled_indexes(
        table_id,
        new_columns,
        new_pk,
        new_constraints,
        new_rows,
        &slot_map,
        None,
        &recompiled_indexes,
    )
}

fn validate_single_check_row<C: rizzdb_sql::CatalogLookup>(
    catalog: &C,
    def: &TableDef,
    _compiled: &CompiledTableConstraints,
    idx: usize,
    row: &Row,
    res: &dyn rizzdb_core::ctx::Resources,
) -> Result<()> {
    let chk = &def.constraints.checks[idx];
    let expr =
        RowExpr::bind_sql_with_catalog(catalog, &chk.expr, RowScope::Table(def), CHECK_CLAUSE)?;
    match expr.eval_row(res, def, row, None)? {
        Value::Bool(true) | Value::Null => Ok(()),
        Value::Bool(false) => Err(Error::check_violation(
            def.name.clone(),
            def.effective_check_name(idx),
        )),
        other => Err(Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!("CHECK constraint must evaluate to boolean, found {other:?}"),
        )),
    }
}

fn exec_add_check(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    check: &CheckConstraint,
) -> Result<()> {
    if let Some(name) = check.name.as_deref()
        && constraint_name_exists(txn, def, name)
    {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::DuplicateObject,
            message: format!(
                "constraint {name:?} for relation {:?} already exists",
                def.name
            ),
        });
    }
    let expr = {
        let cat = crate::reader::ReaderCatalog(&*txn);
        RowExpr::bind_sql_with_catalog(&cat, &check.expr, RowScope::Table(def), CHECK_CLAUSE)?
    };
    if check.validated {
        let stmt = txn.statement();
        let res = stmt.get();
        let cname = check
            .name
            .clone()
            .unwrap_or_else(|| format!("{}_check_{}", def.name, def.constraints.checks.len() + 1));
        txn.scan_chunks(table_id, |chunk| {
            for (_, row) in chunk {
                res.check_cancel()?;
                match expr.eval_row(res, def, &row, None)? {
                    Value::Bool(true) | Value::Null => {}
                    Value::Bool(false) => {
                        return Err(Error::check_violation(def.name.clone(), cname.clone()));
                    }
                    other => {
                        return Err(Error::query_error(
                            QueryErrorKind::DatatypeMismatch,
                            format!("CHECK constraint must evaluate to boolean, found {other:?}"),
                        ));
                    }
                }
            }
            Ok(true)
        })?;
    }
    txn.add_check_constraint(table_id, check.clone())
}

fn exec_add_unique(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    explicit_name: Option<&str>,
    columns: &[String],
) -> Result<()> {
    if columns.is_empty() {
        return Err(Error::query_error(
            QueryErrorKind::Syntax,
            "UNIQUE constraint must specify at least one column",
        ));
    }
    let mut col_ids = Vec::with_capacity(columns.len());
    let mut col_names = Vec::with_capacity(columns.len());
    for col_name in columns {
        let cid = live_col_ci(def, col_name).ok_or_else(|| Error::UnknownColumnName {
            name: col_name.clone(),
        })?;
        if col_ids.contains(&cid) {
            return Err(Error::query_error(
                QueryErrorKind::DuplicateAlias,
                format!("column {col_name:?} specified more than once in UNIQUE constraint"),
            ));
        }
        col_ids.push(cid);
        col_names.push(def.columns[cid.index()].name.as_str());
    }
    let idx_name = if let Some(name) = explicit_name {
        let scoped = super::index_ddl::schema_index_name(&def.name, name);
        if constraint_name_exists(txn, def, name) || txn.index(&scoped).is_some() {
            return Err(Error::InvalidSchema {
                kind: SchemaErrorKind::DuplicateObject,
                message: format!(
                    "constraint {name:?} for relation {:?} already exists",
                    def.name
                ),
            });
        }
        scoped
    } else {
        let (_, bare) = rizzdb_core::split_schema_name(&def.name);
        let base = format!("{bare}_{}_key", col_names.join("_"));
        let mut cand = base.clone();
        let mut suffix = 1usize;
        while constraint_name_exists(txn, def, &cand)
            || txn
                .index(&super::index_ddl::schema_index_name(&def.name, &cand))
                .is_some()
        {
            cand = format!("{base}_{suffix}");
            suffix += 1;
        }
        super::index_ddl::schema_index_name(&def.name, &cand)
    };
    let kind = IndexKind::ordered_plain(col_ids, vec![false; col_names.len()], true);
    let _ = txn.create_index_def(&idx_name, table_id, kind, false)?;
    Ok(())
}

fn exec_add_primary_key(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    explicit_name: Option<&str>,
    columns: &[String],
) -> Result<TableId> {
    if def.has_primary_key() {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::InvalidDefinition,
            message: format!(
                "multiple primary keys for table {:?} are not allowed",
                def.name
            ),
        });
    }
    if columns.is_empty() {
        return Err(Error::query_error(
            QueryErrorKind::Syntax,
            "PRIMARY KEY must specify at least one column",
        ));
    }
    let scoped_pk_name = explicit_name.map(|n| super::index_ddl::schema_index_name(&def.name, n));
    if let (Some(name), Some(scoped)) = (explicit_name, scoped_pk_name.as_deref())
        && (constraint_name_exists(txn, def, name) || txn.index(scoped).is_some())
    {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::DuplicateObject,
            message: format!(
                "constraint {name:?} for relation {:?} already exists",
                def.name
            ),
        });
    }
    let mut old_pk_ids = Vec::with_capacity(columns.len());
    for col_name in columns {
        let cid = live_col_ci(def, col_name).ok_or_else(|| Error::UnknownColumnName {
            name: col_name.clone(),
        })?;
        if old_pk_ids.contains(&cid) {
            return Err(Error::query_error(
                QueryErrorKind::DuplicateAlias,
                format!("column {col_name:?} specified more than once in PRIMARY KEY"),
            ));
        }
        old_pk_ids.push(cid);
    }

    let existing_rows = collect_live_rows(txn, table_id)?;
    for row in &existing_rows {
        for &pk_cid in &old_pk_ids {
            if *row.slot(def, pk_cid) == Value::Null {
                return Err(Error::NullViolation { column: pk_cid });
            }
        }
    }

    let (mut new_columns, slot_map, _, new_constraints) = compact_schema_for_rewrite(def)?;
    let mut new_pk = Vec::with_capacity(old_pk_ids.len());
    for old_cid in old_pk_ids {
        let new_cid = slot_map[&old_cid];
        new_columns[new_cid.index()].nullable = false;
        new_pk.push(new_cid);
    }
    let live_cids: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    let new_rows: Vec<Row> = existing_rows
        .iter()
        .map(|r| project_live_row(def, r, &live_cids))
        .collect();
    txn.rewrite_table(
        table_id,
        new_columns,
        new_pk,
        new_constraints,
        new_rows,
        &slot_map,
        scoped_pk_name,
    )
}

fn resolve_alter_fk(
    txn: &Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    pfk: &ParsedForeignKey,
    validated: bool,
) -> Result<ForeignKeyConstraint> {
    if pfk.columns.is_empty() {
        return Err(Error::query_error(
            QueryErrorKind::Syntax,
            "FOREIGN KEY must reference at least one child column",
        ));
    }
    let mut child_cols = Vec::with_capacity(pfk.columns.len());
    for col_name in &pfk.columns {
        let cid = live_col_ci(def, col_name).ok_or_else(|| Error::UnknownColumnName {
            name: col_name.clone(),
        })?;
        if child_cols.contains(&cid) {
            return Err(Error::query_error(
                QueryErrorKind::DuplicateAlias,
                format!("column {col_name:?} specified more than once in FOREIGN KEY"),
            ));
        }
        child_cols.push(cid);
    }
    let parent_tid = resolve_table(txn, &pfk.parent_table)?;
    let pdef = txn.table_def(parent_tid)?;
    let parent_cols = match &pfk.parent_columns {
        None => {
            if !pdef.has_primary_key() {
                return Err(Error::query_error(
                    QueryErrorKind::Syntax,
                    format!(
                        "there is no primary key for referenced table {:?}",
                        pdef.name
                    ),
                ));
            }
            pdef.primary_key.clone()
        }
        Some(names) => {
            if names.is_empty() {
                return Err(Error::query_error(
                    QueryErrorKind::Syntax,
                    "FOREIGN KEY REFERENCES column list cannot be empty",
                ));
            }
            let mut ids = Vec::with_capacity(names.len());
            for pname in names {
                let pcid = live_col_ci(&pdef, pname).ok_or_else(|| Error::UnknownColumnName {
                    name: pname.clone(),
                })?;
                if ids.contains(&pcid) {
                    return Err(Error::query_error(
                        QueryErrorKind::DuplicateAlias,
                        format!(
                            "referenced column {pname:?} specified more than once in FOREIGN KEY"
                        ),
                    ));
                }
                ids.push(pcid);
            }
            let target_sorted = sorted_cols(&ids);
            let matches_pk =
                pdef.has_primary_key() && sorted_cols(&pdef.primary_key) == target_sorted;
            let matches_uniq = txn
                .active_unique_indexes_of(parent_tid)
                .into_iter()
                .any(|ix| {
                    ix.is_constraint_eligible_unique()
                        && ix
                            .plain_full_ordered_columns()
                            .is_some_and(|cols| sorted_cols(&cols) == target_sorted)
                });
            if !matches_pk && !matches_uniq {
                return Err(Error::InvalidSchema {
                    kind: SchemaErrorKind::InvalidDefinition,
                    message: format!(
                        "there is no unique constraint matching given keys for referenced table {:?}",
                        pdef.name
                    ),
                });
            }
            ids
        }
    };
    if child_cols.len() != parent_cols.len() {
        return Err(Error::query_error(
            QueryErrorKind::Syntax,
            format!(
                "FOREIGN KEY column count ({}) does not match referenced column count ({})",
                child_cols.len(),
                parent_cols.len()
            ),
        ));
    }
    for (&ccid, &pcid) in child_cols.iter().zip(&parent_cols) {
        let ctype = def.columns[ccid.index()].data_type;
        let ptype = pdef.columns[pcid.index()].data_type;
        if !fk_types_compatible(ctype, ptype) {
            return Err(Error::query_error(
                QueryErrorKind::DatatypeMismatch,
                format!(
                    "FOREIGN KEY column {:?} type {ctype:?} does not match referenced column type {ptype:?}",
                    def.columns[ccid.index()].name
                ),
            ));
        }
    }
    let _ = table_id;
    Ok(ForeignKeyConstraint {
        name: pfk.name.clone(),
        columns: child_cols,
        parent_table: parent_tid,
        parent_columns: parent_cols,
        on_delete: pfk.on_delete,
        on_update: pfk.on_update,
        validated,
    })
}

fn validate_fk_rows(txn: &mut Txn<'_>, def: &TableDef, fk: &ForeignKeyConstraint) -> Result<()> {
    let existing_rows = collect_live_rows(txn, def.id)?;
    let mut single_fk_def = def.clone();
    single_fk_def.constraints.foreign_keys = vec![fk.clone()];
    let stmt = txn.statement();
    let res = stmt.get();
    for row in &existing_rows {
        res.check_cancel()?;
        check_row_foreign_keys(txn, &single_fk_def, row)?;
    }
    Ok(())
}

fn exec_add_foreign_key(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    pfk: &ParsedForeignKey,
    validated: bool,
) -> Result<()> {
    if let Some(name) = pfk.name.as_deref()
        && constraint_name_exists(txn, def, name)
    {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::DuplicateObject,
            message: format!(
                "constraint {name:?} for relation {:?} already exists",
                def.name
            ),
        });
    }
    let fk = resolve_alter_fk(txn, table_id, def, pfk, validated)?;
    if validated {
        validate_fk_rows(txn, def, &fk)?;
    }
    txn.add_foreign_key_constraint(table_id, fk)
}

fn exec_validate_constraint(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    name: &str,
) -> Result<()> {
    for (i, chk) in def.constraints.checks.iter().enumerate() {
        if def.effective_check_name(i) == name {
            if chk.validated {
                return Ok(());
            }
            let expr = {
                let cat = crate::reader::ReaderCatalog(&*txn);
                RowExpr::bind_sql_with_catalog(&cat, &chk.expr, RowScope::Table(def), CHECK_CLAUSE)?
            };
            let stmt = txn.statement();
            let res = stmt.get();
            txn.scan_chunks(table_id, |chunk| {
                for (_, row) in chunk {
                    res.check_cancel()?;
                    match expr.eval_row(res, def, &row, None)? {
                        Value::Bool(true) | Value::Null => {}
                        Value::Bool(false) => {
                            return Err(Error::check_violation(def.name.clone(), name.to_owned()));
                        }
                        other => {
                            return Err(Error::query_error(
                                QueryErrorKind::DatatypeMismatch,
                                format!(
                                    "CHECK constraint must evaluate to boolean, found {other:?}"
                                ),
                            ));
                        }
                    }
                }
                Ok(true)
            })?;
            return txn.validate_constraint(table_id, name);
        }
    }
    for fk in &def.constraints.foreign_keys {
        if def.effective_fk_name(fk) == name || fk_display_name(def, fk) == name {
            if fk.validated {
                return Ok(());
            }
            validate_fk_rows(txn, def, fk)?;
            return txn.validate_constraint(table_id, &def.effective_fk_name(fk));
        }
    }
    // Unique and PK constraints are always validated at creation time; PG accepts VALIDATE on
    // them or rejects non-existent constraints with 42704.
    if find_unique_constraint_index(def, &txn.indexes_of(table_id), name, true).is_some() {
        return Ok(());
    }
    Err(Error::query_error(
        QueryErrorKind::UndefinedObject,
        format!(
            "constraint {name:?} of relation {:?} does not exist",
            def.name
        ),
    ))
}

pub(super) fn drop_column_dependent_fks(
    txn: &mut Txn<'_>,
    table_id: TableId,
    cid: ColumnId,
) -> Result<()> {
    let tables = txn.live_tables();
    for other in tables {
        let to_drop: Vec<String> = other
            .constraints
            .foreign_keys
            .iter()
            .filter(|fk| {
                (other.id == table_id && fk.columns.contains(&cid))
                    || (fk.parent_table == table_id && fk.parent_columns.contains(&cid))
            })
            .map(|fk| other.effective_fk_name(fk))
            .collect();
        for fk_name in to_drop {
            txn.drop_foreign_key_constraint(other.id, &fk_name)?;
        }
    }
    Ok(())
}

fn drop_or_reject_incoming_fks_for_key(
    txn: &mut Txn<'_>,
    parent_tid: TableId,
    key_cols: &[ColumnId],
    cascade: bool,
    exclude_idx: Option<rizzdb_core::IndexId>,
) -> Result<()> {
    let target_sorted = sorted_cols(key_cols);
    let other_unique_exists = txn
        .active_unique_indexes_of(parent_tid)
        .into_iter()
        .any(|ix| {
            Some(ix.id) != exclude_idx
                && ix.is_constraint_eligible_unique()
                && ix
                    .plain_full_ordered_columns()
                    .is_some_and(|cols| sorted_cols(&cols) == target_sorted)
        });
    if other_unique_exists {
        return Ok(());
    }
    let tables = txn.live_tables();
    for other in tables {
        let matching: Vec<String> = other
            .constraints
            .foreign_keys
            .iter()
            .filter(|fk| {
                fk.parent_table == parent_tid && sorted_cols(&fk.parent_columns) == target_sorted
            })
            .map(|fk| other.effective_fk_name(fk))
            .collect();
        if !matching.is_empty() {
            if !cascade {
                return Err(Error::DependentObjectsStillExist {
                    message: format!(
                        "cannot drop constraint because foreign key {:?} on table {:?} depends on it; use CASCADE",
                        matching[0], other.name
                    ),
                });
            }
            for fk_name in matching {
                txn.drop_foreign_key_constraint(other.id, &fk_name)?;
            }
        }
    }
    Ok(())
}

fn exec_drop_constraint(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    if_exists: bool,
    name: &str,
    cascade: bool,
) -> Result<TableId> {
    // 1. CHECK constraint
    for i in 0..def.constraints.checks.len() {
        if def.effective_check_name(i) == name {
            txn.drop_check_constraint(table_id, name)?;
            return Ok(table_id);
        }
    }
    // 2. FOREIGN KEY constraint
    for fk in &def.constraints.foreign_keys {
        if def.effective_fk_name(fk) == name || fk_display_name(def, fk) == name {
            txn.drop_foreign_key_constraint(table_id, &def.effective_fk_name(fk))?;
            return Ok(table_id);
        }
    }
    // 3. PRIMARY KEY constraint
    if let Some(pk_idx_id) = def.primary_key_index {
        let pk_idx = txn
            .indexes_of(table_id)
            .into_iter()
            .find(|ix| ix.id == pk_idx_id);
        let pk_matches = pk_idx
            .as_ref()
            .is_some_and(|ix| constraint_name_matches_stored(def, &ix.name, name));
        if pk_matches {
            drop_or_reject_incoming_fks_for_key(
                txn,
                table_id,
                &def.primary_key,
                cascade,
                Some(pk_idx_id),
            )?;
            let fresh_def = txn.table_def(table_id)?;
            let existing_rows = collect_live_rows(txn, table_id)?;
            let (new_columns, slot_map, _, new_constraints) =
                compact_schema_for_rewrite(&fresh_def)?;
            let live_cids: Vec<ColumnId> = fresh_def.live_columns().map(|(c, _)| c).collect();
            let new_rows: Vec<Row> = existing_rows
                .iter()
                .map(|r| project_live_row(&fresh_def, r, &live_cids))
                .collect();
            return txn.rewrite_table(
                table_id,
                new_columns,
                Vec::new(),
                new_constraints,
                new_rows,
                &slot_map,
                None,
            );
        }
    }
    // 4. UNIQUE secondary index constraint
    let indexes = txn.indexes_of(table_id);
    if let Some(ix) = find_unique_constraint_index(def, &indexes, name, false) {
        if cascade {
            drop_or_reject_incoming_fks_for_key(txn, table_id, &ix.columns(), true, Some(ix.id))?;
        } else {
            check_drop_index_fks(txn, ix.id)?;
        }
        txn.drop_index(ix.id)?;
        return Ok(table_id);
    }
    if if_exists {
        return Ok(table_id);
    }
    Err(Error::query_error(
        QueryErrorKind::UndefinedObject,
        format!(
            "constraint {name:?} of relation {:?} does not exist",
            def.name
        ),
    ))
}

fn exec_rename_constraint(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    old_name: &str,
    new_name: &str,
) -> Result<()> {
    let scoped_new = super::index_ddl::schema_index_name(&def.name, new_name);
    if old_name != new_name
        && (constraint_name_exists(txn, def, new_name) || txn.index(&scoped_new).is_some())
    {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::DuplicateObject,
            message: format!(
                "constraint {new_name:?} for relation {:?} already exists",
                def.name
            ),
        });
    }
    for i in 0..def.constraints.checks.len() {
        if def.effective_check_name(i) == old_name {
            return txn.rename_constraint(table_id, old_name, new_name);
        }
    }
    for fk in &def.constraints.foreign_keys {
        if def.effective_fk_name(fk) == old_name || fk_display_name(def, fk) == old_name {
            return txn.rename_constraint(table_id, &def.effective_fk_name(fk), new_name);
        }
    }
    let indexes = txn.indexes_of(table_id);
    if let Some(ix) = find_unique_constraint_index(def, &indexes, old_name, true) {
        return txn.rename_index(ix.id, &scoped_new);
    }
    Err(Error::query_error(
        QueryErrorKind::UndefinedObject,
        format!(
            "constraint {old_name:?} of relation {:?} does not exist",
            def.name
        ),
    ))
}
