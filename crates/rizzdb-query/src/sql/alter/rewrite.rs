//! Streaming table-rewrite `ALTER TABLE` operations (`ADD COLUMN`, `SET/DROP NOT NULL`,
//! `ALTER COLUMN TYPE`) backed by `MemoryGuard`-metered `Txn::rewrite_table_streaming`.

use std::collections::BTreeMap;

use rizzdb_core::{
    CastTarget, CatalogDeparseCtx, CatalogExpr, CheckConstraint, ColumnDef, ColumnId,
    ColumnTypeBound, DataType, Error, ForeignKeyConstraint, FxMap, QueryErrorKind, Result, Row,
    SchemaErrorKind, TableConstraints, TableDef, TableId, Value,
};
use rizzdb_sql::utility::AlterAddColumn;
use rizzdb_sql::{ColumnBinding, ScopeId, SlotId, TypedExpr};
use rizzdb_txn::Txn;

use super::constraints::{
    eval_single_catalog_check_values, exec_add_check, exec_add_foreign_key, exec_add_primary_key,
    exec_add_unique,
};
use super::{fk_types_compatible, table_has_any_live_row};
use crate::sql::catalog_funcs::snapshot_funcs;
use crate::sql::constraints::{
    bind_and_validate_default_expr, catalog_expr_calls_catalog_func, validate_bound_default_expr,
    validate_table_checks,
};
use crate::sql::ddl::build_sequence_def;
use crate::sql::live_col_ci;
use crate::sql::pg_catalog::CatalogFnSnapshot;
use crate::sql::row_expr::{RowClause, RowEval, RowExpr, RowScope};

const USING_CLAUSE: RowClause<'static> = RowClause {
    place: "in ALTER COLUMN USING expression",
    params: false,
    subqueries: false,
};

pub(super) type CompactedSchema = (
    Vec<ColumnDef>,
    FxMap<ColumnId, ColumnId>,
    Vec<ColumnId>,
    TableConstraints,
);

/// Compacts `def`'s live columns into dense `0..N` slots, returning `(new_columns, slot_map,
/// remapped_pk, remapped_constraints)`.
///
/// Self-referencing foreign keys retain their old `parent_columns` because
/// `Txn::rewrite_table_streaming` remaps `parent_columns` through `slot_map` alongside
/// `parent_table`.
pub(super) fn compact_schema_for_rewrite(def: &TableDef) -> Result<CompactedSchema> {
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
                e.insert(CatalogExpr::Literal(fallback.clone()));
            }
        }
    }

    let mut col_remap = vec![None; def.columns.len()];
    for (&old_cid, &new_cid) in &slot_map {
        if let Some(slot) = col_remap.get_mut(old_cid.index()) {
            *slot = Some(new_cid);
        }
    }
    let checks: Vec<CheckConstraint> = def
        .constraints
        .checks
        .iter()
        .filter_map(|chk| {
            chk.expr
                .remap_columns(&col_remap)
                .map(|expr| CheckConstraint {
                    name: chk.name.clone(),
                    expr,
                    validated: chk.validated,
                })
        })
        .collect();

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
        checks,
        foreign_keys,
        type_bounds,
        dropped_defaults: Default::default(),
    };
    Ok((new_columns, slot_map, new_pk, constraints))
}

pub(super) fn project_live_values(def: &TableDef, row: &Row, live_cids: &[ColumnId]) -> Vec<Value> {
    let mut vals = Vec::with_capacity(live_cids.len());
    for &cid in live_cids {
        vals.push(row.slot(def, cid).clone());
    }
    vals
}

fn eval_catalog_default_for_column(
    expr: &CatalogExpr,
    dt: DataType,
    type_bound: Option<ColumnTypeBound>,
    res: &dyn rizzdb_core::ctx::Resources,
    catalog_funcs: Option<&rizzdb_exec::ctx::CatalogFuncs>,
) -> Result<Value> {
    let hook = |name: &str, args: &[Value]| catalog_funcs.and_then(|f| f(name, args));
    let ctx = rizzdb_exec::funcs::catalog_eval::CatalogEvalCtx::constant(res).with_catalog_funcs(
        catalog_funcs.map(|_| &hook as rizzdb_exec::funcs::catalog_eval::CatalogFuncHook<'_>),
    );
    let raw = rizzdb_exec::funcs::catalog_eval::eval_catalog_expr(&ctx, expr)?
        .coerce_for_assignment_with_enums(dt, res.time_zone(), &|id| res.enum_def(id))?;
    if let Some(tb) = type_bound {
        tb.enforce_assignment(raw)
    } else {
        Ok(raw)
    }
}

pub(super) fn exec_add_column(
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
    let resolved_col = crate::sql::enums::resolve_parsed_column(txn, &add.column)?;

    // Create owned sequence for SERIAL / IDENTITY columns before backfilling so its SequenceId
    // can be bound directly into the column DEFAULT CatalogExpr.
    let mut created_seq_name: Option<rizzdb_core::ObjectName> = None;
    let mut effective_default_expr: Option<CatalogExpr> = None;
    if let Some(auto) = &add.auto_sequence {
        let (tbl_schema, tbl_bare) = (def.name.schema(), def.name.name());
        let base_bare = format!("{tbl_bare}_{}_seq", auto.column);
        let mut cand_bare = base_bare.clone();
        let mut cand_key = rizzdb_core::ObjectName::new(tbl_schema, &cand_bare);
        let mut suffix = 1usize;
        while txn.sequence_def(&cand_key).is_some()
            || txn.table(&cand_key).is_ok()
            || txn.view(&cand_key).is_some()
        {
            cand_bare = format!("{base_bare}_{suffix}");
            cand_key = rizzdb_core::ObjectName::new(tbl_schema, &cand_bare);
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
        let seq_id = txn
            .create_sequence_returning_id(seq_def, false)?
            .expect("fresh auto-sequence must be created");
        let expr = rizzdb_sql::nextval_sequence_expr(seq_id);
        let stmt = txn.statement();
        validate_bound_default_expr(
            &expr,
            expr.static_data_type(&[]),
            &resolved_col,
            add.type_bound,
            stmt.get(),
        )?;
        effective_default_expr = Some(expr);
        created_seq_name = Some(cand_key);
    } else if let Some(expr_sql) = &add.default_expr {
        let stmt = txn.statement();
        let cat = crate::reader::ReaderCatalog(&*txn);
        let expr = bind_and_validate_default_expr(
            &cat,
            &resolved_col,
            add.type_bound,
            expr_sql,
            stmt.get(),
        )?;
        effective_default_expr = Some(expr);
    }

    let stmt = txn.statement();
    let res = stmt.get();
    let has_rows = table_has_any_live_row(txn, table_id)?;
    let new_col_cid: ColumnId;

    if !has_rows {
        // Fast metadata-only path for empty tables: storage backfill value is never read for
        // non-existent rows, while `default_exprs` stores the real compiled default for new inserts.
        let storage_default = if let Some(expr) = &effective_default_expr {
            if catalog_expr_calls_catalog_func(expr) {
                if resolved_col.nullable {
                    Value::Null
                } else {
                    resolved_col.data_type.sample_value()
                }
            } else {
                let snap = CatalogFnSnapshot::of(&*txn);
                let cf = snapshot_funcs(snap);
                eval_catalog_default_for_column(
                    expr,
                    resolved_col.data_type,
                    add.type_bound,
                    res,
                    Some(cf.as_ref()),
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
        if let Some(expr) = effective_default_expr {
            txn.set_column_default(table_id, new_col_cid, expr)?;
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
        // Non-empty table with DEFAULT or SERIAL/IDENTITY: backfill each row via bounded streaming
        // table rewrite so volatile defaults (e.g. `nextval`, `random`, `gen_random_uuid`) and
        // `Column` storage nullability bitmaps stay exact without materializing the table in RAM.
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
        if let Some(expr) = &effective_default_expr {
            new_constraints
                .default_exprs
                .insert(new_col_cid, expr.clone());
        }

        let snap = CatalogFnSnapshot::of(&*txn);
        let cf = snapshot_funcs(snap);

        table_id = txn.rewrite_table_streaming(
            table_id,
            new_columns,
            new_pk,
            new_constraints,
            &slot_map,
            None,
            |old_row| {
                let mut vals = Vec::with_capacity(live_cids.len() + 1);
                for &cid in &live_cids {
                    vals.push(old_row.slot(def, cid).clone());
                }
                let col_val = if let Some(expr) = effective_default_expr.as_ref() {
                    eval_catalog_default_for_column(
                        expr,
                        resolved_col.data_type,
                        add.type_bound,
                        res,
                        Some(cf.as_ref()),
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
                Ok(vals)
            },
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

pub(super) fn exec_set_not_null(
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
    let (mut new_columns, slot_map, new_pk, new_constraints) = compact_schema_for_rewrite(def)?;
    let new_cid = slot_map[&cid];
    new_columns[new_cid.index()].nullable = false;
    let live_cids: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    txn.rewrite_table_streaming(
        table_id,
        new_columns,
        new_pk,
        new_constraints,
        &slot_map,
        None,
        |row| {
            if *row.slot(def, cid) == Value::Null {
                return Err(Error::NullViolation { column: cid });
            }
            Ok(project_live_values(def, row, &live_cids))
        },
    )
}

pub(super) fn exec_drop_not_null(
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
    let (mut new_columns, slot_map, new_pk, new_constraints) = compact_schema_for_rewrite(def)?;
    let new_cid = slot_map[&cid];
    new_columns[new_cid.index()].nullable = true;
    let live_cids: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    txn.rewrite_table_streaming(
        table_id,
        new_columns,
        new_pk,
        new_constraints,
        &slot_map,
        None,
        |row| Ok(project_live_values(def, row, &live_cids)),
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

#[allow(clippy::too_many_arguments)]
pub(super) fn exec_alter_column_type(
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

    // Build target schema and validate existing DEFAULT, CHECK, and USING expressions once before
    // streaming live rows.
    let (mut new_columns, slot_map, new_pk, mut new_constraints) = compact_schema_for_rewrite(def)?;
    let new_cid = slot_map[&cid];
    new_columns[new_cid.index()].data_type = target_type;
    if let Some(tb) = target_bound {
        new_constraints.type_bounds.insert(new_cid, tb);
    } else {
        new_constraints.type_bounds.remove(&new_cid);
    }

    let (preview_def, bound_using, cf) = {
        let cat = crate::reader::ReaderCatalog(&*txn);
        let enum_lookup = |id: rizzdb_core::EnumTypeId| txn.enum_def(id);
        let seq_lookup = |id: rizzdb_core::SequenceId| txn.sequence_by_id(id);
        let deparse_ctx = CatalogDeparseCtx::new(&enum_lookup, &seq_lookup);
        if let Some(old_default) = new_constraints.default_exprs.get(&new_cid).cloned() {
            let default_sql = old_default.format_sql_with_ctx(None, deparse_ctx);
            let rebound = bind_and_validate_default_expr(
                &cat,
                &new_columns[new_cid.index()],
                target_bound,
                &default_sql,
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
            new_constraints.default_exprs.insert(new_cid, rebound);
        }

        let mut preview_def = TableDef {
            id: table_id,
            name: def.name.clone(),
            columns: new_columns.clone(),
            primary_key: new_pk.clone(),
            primary_key_index: None,
            storage: def.storage,
            evolution: rizzdb_core::Evolution::default(),
            constraints: new_constraints.clone(),
        };
        // Re-bind any CHECK constraint referencing the altered column so type mismatches are
        // rejected and implicit coercions / literal types match the new column type.
        for chk in &mut new_constraints.checks {
            if chk.expr.references_column(new_cid) {
                let chk_sql = chk
                    .expr
                    .format_sql_with_ctx(Some(&preview_def), deparse_ctx);
                chk.expr =
                    rizzdb_sql::bind_check_expr(&cat, RowScope::Table(&preview_def), &chk_sql)?;
            }
        }
        preview_def.constraints.checks = new_constraints.checks.clone();
        validate_table_checks(&preview_def)?;

        let bound_using = using_expr
            .map(|sql| {
                RowExpr::bind_sql_with_catalog(&cat, sql, RowScope::Table(def), USING_CLAUSE)
            })
            .transpose()?;
        let snap = CatalogFnSnapshot::of(&*txn);
        let cf = snapshot_funcs(snap);
        (preview_def, bound_using, cf)
    };

    let recompiled_indexes = crate::sql::alter_index::recompile_indexes_for_type_change(
        txn,
        table_id,
        def,
        &preview_def,
        cid,
        &slot_map,
    )?;

    let live_cids: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    let preview_col_types: Vec<DataType> =
        preview_def.columns.iter().map(|c| c.data_type).collect();
    let validated_checks: Vec<(&CatalogExpr, String)> = preview_def
        .constraints
        .checks
        .iter()
        .enumerate()
        .filter(|(_, chk)| chk.validated)
        .map(|(i, chk)| (&chk.expr, preview_def.effective_check_name(i)))
        .collect();

    let implicit_cast_expr = TypedExpr::Cast {
        expr: Box::new(TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(0),
            depth: 0,
            data_type: old_col.data_type,
        })),
        target: cast_target_for(target_type, None),
    };

    txn.rewrite_table_streaming_with_recompiled_indexes(
        table_id,
        new_columns,
        new_pk,
        new_constraints,
        &slot_map,
        None,
        &recompiled_indexes,
        |old_row| {
            let converted = if let Some(using_bound) = bound_using.as_ref() {
                let v = using_bound.eval_row_with_catalog(res, def, old_row, cf.as_ref())?;
                let coerced = if v == Value::Null {
                    Value::Null
                } else if let Value::Text(s) = &v
                    && target_type != DataType::Text
                {
                    crate::sql::enums::parse_text_for_assignment(target_type, s, res)?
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
                    let cast_val = crate::sql::expr_eval::eval_typed_expr(
                        res,
                        &implicit_cast_expr,
                        &[old_val],
                        &[],
                    )?;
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
            let vals: Vec<Value> = live_cids
                .iter()
                .map(|&c| {
                    if c == cid {
                        converted.clone()
                    } else {
                        old_row.slot(def, c).clone()
                    }
                })
                .collect();
            // Validate all validated CHECK constraints against the converted row.
            for (expr, cname) in &validated_checks {
                eval_single_catalog_check_values(
                    &preview_def,
                    &preview_col_types,
                    expr,
                    cname,
                    &vals,
                    res,
                )?;
            }
            Ok(vals)
        },
    )
}
