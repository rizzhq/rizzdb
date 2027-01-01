//! Constraint `ALTER TABLE` operations (`ADD/DROP/RENAME/VALIDATE CONSTRAINT`,
//! `ADD/DROP PRIMARY KEY`) with streaming validation and bounded table rewrites.

use rizzdb_core::{
    CatalogExpr, CheckConstraint, ColumnId, DataType, Error, ForeignKeyConstraint, IndexKind,
    QueryErrorKind, Result, SchemaErrorKind, TableDef, TableId, Value,
};
use rizzdb_exec::{check_fk_tuple, fk_display_name};
use rizzdb_sql::ParsedCheckConstraint;
use rizzdb_sql::utility::ParsedForeignKey;
use rizzdb_txn::Txn;

use super::rewrite::{compact_schema_for_rewrite, project_live_values};
use super::{constraint_name_exists, fk_types_compatible, sorted_cols};
use crate::sql::constraints::check_drop_index_fks;
use crate::sql::ddl::resolve_table;
use crate::sql::live_col_ci;
use crate::sql::pg_catalog::find_unique_constraint_index;
use crate::sql::row_expr::RowScope;

pub(super) fn eval_single_catalog_check_values(
    def: &TableDef,
    col_types: &[DataType],
    expr: &CatalogExpr,
    cname: &str,
    vals: &[Value],
    res: &dyn rizzdb_core::ctx::Resources,
) -> Result<()> {
    let ctx = rizzdb_exec::funcs::catalog_eval::CatalogEvalCtx::for_row(vals, col_types, res);
    match rizzdb_exec::funcs::catalog_eval::eval_catalog_expr(&ctx, expr)? {
        Value::Bool(true) | Value::Null => Ok(()),
        Value::Bool(false) => Err(Error::check_violation(
            def.name.display_sql(),
            cname.to_owned(),
        )),
        other => Err(Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!("CHECK constraint must evaluate to boolean, found {other:?}"),
        )),
    }
}

pub(super) fn exec_add_check(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    check: &ParsedCheckConstraint,
) -> Result<()> {
    if let Some(name) = check.name.as_deref()
        && constraint_name_exists(txn, def, name)
    {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::DuplicateObject,
            message: format!(
                "constraint {name:?} for relation {:?} already exists",
                def.name.display_sql()
            ),
        });
    }
    let expr = {
        let cat = crate::reader::ReaderCatalog(&*txn);
        rizzdb_sql::bind_check_expr(&cat, RowScope::Table(def), &check.expr_sql)?
    };
    if check.validated {
        let stmt = txn.statement();
        let res = stmt.get();
        let col_types: Vec<DataType> = def.columns.iter().map(|c| c.data_type).collect();
        let cname = check.name.clone().unwrap_or_else(|| {
            format!(
                "{}_check_{}",
                def.name.name(),
                def.constraints.checks.len() + 1
            )
        });
        txn.scan_chunks(table_id, |chunk| {
            for (_, row) in chunk {
                res.check_cancel()?;
                eval_single_catalog_check_values(
                    def,
                    &col_types,
                    &expr,
                    &cname,
                    row.values(),
                    res,
                )?;
            }
            Ok(true)
        })?;
    }
    txn.add_check_constraint(
        table_id,
        CheckConstraint {
            name: check.name.clone(),
            expr,
            validated: check.validated,
        },
    )
}

pub(super) fn exec_add_unique(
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
    let schema = def.name.schema();
    let idx_name = if let Some(name) = explicit_name {
        if constraint_name_exists(txn, def, name) || txn.index(schema, name).is_some() {
            return Err(Error::InvalidSchema {
                kind: SchemaErrorKind::DuplicateObject,
                message: format!(
                    "constraint {name:?} for relation {:?} already exists",
                    def.name.display_sql()
                ),
            });
        }
        name.to_owned()
    } else {
        let base = format!("{}_{}_key", def.name.name(), col_names.join("_"));
        let mut cand = base.clone();
        let mut suffix = 1usize;
        while constraint_name_exists(txn, def, &cand) || txn.index(schema, &cand).is_some() {
            cand = format!("{base}_{suffix}");
            suffix += 1;
        }
        cand
    };
    let kind = IndexKind::ordered_plain(col_ids, vec![false; col_names.len()], true);
    let _ = txn.create_index_def(&idx_name, table_id, kind, false)?;
    Ok(())
}

pub(super) fn exec_add_primary_key(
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
                def.name.display_sql()
            ),
        });
    }
    if columns.is_empty() {
        return Err(Error::query_error(
            QueryErrorKind::Syntax,
            "PRIMARY KEY must specify at least one column",
        ));
    }
    if let Some(name) = explicit_name
        && (constraint_name_exists(txn, def, name) || txn.index(def.name.schema(), name).is_some())
    {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::DuplicateObject,
            message: format!(
                "constraint {name:?} for relation {:?} already exists",
                def.name.display_sql()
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

    let (mut new_columns, slot_map, _, new_constraints) = compact_schema_for_rewrite(def)?;
    let mut new_pk = Vec::with_capacity(old_pk_ids.len());
    for &old_cid in &old_pk_ids {
        let new_cid = slot_map[&old_cid];
        new_columns[new_cid.index()].nullable = false;
        new_pk.push(new_cid);
    }
    let live_cids: Vec<ColumnId> = def.live_columns().map(|(c, _)| c).collect();
    txn.rewrite_table_streaming(
        table_id,
        new_columns,
        new_pk,
        new_constraints,
        &slot_map,
        explicit_name.map(str::to_owned),
        |row| {
            for &pk_cid in &old_pk_ids {
                if *row.slot(def, pk_cid) == Value::Null {
                    return Err(Error::NullViolation { column: pk_cid });
                }
            }
            Ok(project_live_values(def, row, &live_cids))
        },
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
                        pdef.name.display_sql()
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
                        pdef.name.display_sql()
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

/// Validates existing child rows against `fk` using a `MemoryGuard`-bounded `RowSpillBuffer` of
/// projected non-null FK tuples (never materializing full rows in memory) and registers each
/// parent lookup for commit-time SI coordination.
fn validate_fk_rows(txn: &mut Txn<'_>, def: &TableDef, fk: &ForeignKeyConstraint) -> Result<()> {
    let stmt = txn.statement();
    let res = stmt.get();
    let mut staged = txn.row_spill_buffer();
    txn.scan_chunks(def.id, |chunk| {
        for (_, row) in chunk {
            res.check_cancel()?;
            let mut vals = Vec::with_capacity(fk.columns.len());
            let mut has_null = false;
            for &cid in &fk.columns {
                let v = row.slot(def, cid);
                if *v == Value::Null {
                    has_null = true;
                    break;
                }
                vals.push(v.clone());
            }
            if !has_null {
                staged.push(vals)?;
            }
        }
        Ok(true)
    })?;
    staged.for_each_row(|vals| {
        res.check_cancel()?;
        check_fk_tuple(txn, def, fk, &vals)
    })
}

pub(super) fn exec_add_foreign_key(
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
                def.name.display_sql()
            ),
        });
    }
    let fk = resolve_alter_fk(txn, table_id, def, pfk, validated)?;
    if validated {
        validate_fk_rows(txn, def, &fk)?;
    }
    txn.add_foreign_key_constraint(table_id, fk)
}

pub(super) fn exec_validate_constraint(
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
            let stmt = txn.statement();
            let res = stmt.get();
            let col_types: Vec<DataType> = def.columns.iter().map(|c| c.data_type).collect();
            txn.scan_chunks(table_id, |chunk| {
                for (_, row) in chunk {
                    res.check_cancel()?;
                    eval_single_catalog_check_values(
                        def,
                        &col_types,
                        &chk.expr,
                        name,
                        row.values(),
                        res,
                    )?;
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
            def.name.display_sql()
        ),
    ))
}

pub(in crate::sql) fn drop_column_dependent_fks(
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
                        matching[0],
                        other.name.display_sql()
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

pub(super) fn exec_drop_constraint(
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
        let pk_matches = pk_idx.as_ref().is_some_and(|ix| ix.name == name);
        if pk_matches {
            drop_or_reject_incoming_fks_for_key(
                txn,
                table_id,
                &def.primary_key,
                cascade,
                Some(pk_idx_id),
            )?;
            let fresh_def = txn.table_def(table_id)?;
            let (new_columns, slot_map, _, new_constraints) =
                compact_schema_for_rewrite(&fresh_def)?;
            let live_cids: Vec<ColumnId> = fresh_def.live_columns().map(|(c, _)| c).collect();
            return txn.rewrite_table_streaming(
                table_id,
                new_columns,
                Vec::new(),
                new_constraints,
                &slot_map,
                None,
                |row| Ok(project_live_values(&fresh_def, row, &live_cids)),
            );
        }
    }
    // 4. UNIQUE secondary index constraint
    let indexes = txn.indexes_of(table_id);
    if let Some(ix) = find_unique_constraint_index(def, &indexes, name, false) {
        if cascade {
            drop_or_reject_incoming_fks_for_key(txn, table_id, &ix.columns(), true, Some(ix.id))?;
        } else {
            check_drop_index_fks(txn, ix.id, false)?;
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
            def.name.display_sql()
        ),
    ))
}

pub(super) fn exec_rename_constraint(
    txn: &mut Txn<'_>,
    table_id: TableId,
    def: &TableDef,
    old_name: &str,
    new_name: &str,
) -> Result<()> {
    if old_name != new_name
        && (constraint_name_exists(txn, def, new_name)
            || txn.index(def.name.schema(), new_name).is_some())
    {
        return Err(Error::InvalidSchema {
            kind: SchemaErrorKind::DuplicateObject,
            message: format!(
                "constraint {new_name:?} for relation {:?} already exists",
                def.name.display_sql()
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
        return txn.rename_index(ix.id, new_name);
    }
    Err(Error::query_error(
        QueryErrorKind::UndefinedObject,
        format!(
            "constraint {old_name:?} of relation {:?} does not exist",
            def.name.display_sql()
        ),
    ))
}
