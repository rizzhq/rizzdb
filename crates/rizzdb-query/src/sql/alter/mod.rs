//! Migration-grade transactional `ALTER TABLE` execution (`docs/internals/mvcc-and-transactions.md`).
//!
//! Dispatches in-place metadata alterations (`RENAME TO`, `SET/DROP DEFAULT`, `ADD/DROP/RENAME/
//! VALIDATE CONSTRAINT`) directly onto `Txn` catalog operations, and routes schema-shape /
//! storage-layout changes (`SET/DROP NOT NULL`, `ALTER COLUMN TYPE`, `ADD/DROP PRIMARY KEY`,
//! and backfilled `ADD COLUMN`) through bounded streaming `Txn::rewrite_table_streaming`.

mod constraints;
mod rewrite;

use rizzdb_core::{
    ColumnId, DataType, Error, Result, SchemaChange, SchemaErrorKind, TableDef, TableId,
};
use rizzdb_exec::fk_display_name;
use rizzdb_sql::utility::AlterTableOp;
use rizzdb_txn::Txn;

use super::constraints::{
    bind_and_validate_default_expr, check_drop_column_fks, validate_table_checks,
};
use super::ddl::resolve_table;
use super::live_col_ci;
use super::pg_catalog::find_unique_constraint_index;

pub(super) use constraints::drop_column_dependent_fks;

use constraints::{
    exec_add_check, exec_add_foreign_key, exec_add_primary_key, exec_add_unique,
    exec_drop_constraint, exec_rename_constraint, exec_validate_constraint,
};
use rewrite::{exec_add_column, exec_alter_column_type, exec_drop_not_null, exec_set_not_null};

pub(super) fn sorted_cols(cols: &[ColumnId]) -> Vec<ColumnId> {
    let mut out = cols.to_vec();
    out.sort();
    out
}

pub(super) fn fk_types_compatible(a: DataType, b: DataType) -> bool {
    a == b || (a.is_integer() && b.is_integer())
}

/// Returns `true` if `table_id` has at least one live row visible to `txn`, stopping on the
/// very first live row (`O(1)` memory and I/O).
pub(super) fn table_has_any_live_row(txn: &Txn<'_>, table_id: TableId) -> Result<bool> {
    let stmt = txn.statement();
    let res = stmt.get();
    let mut found = false;
    txn.scan_chunks(table_id, |chunk| {
        res.check_cancel()?;
        if !chunk.is_empty() {
            found = true;
            return Ok(false);
        }
        Ok(true)
    })?;
    Ok(found)
}

/// Executes an ordered list of `ALTER TABLE` actions atomically inside the caller's statement
/// savepoint, re-resolving the table definition after each action (since table rewrites allocate a
/// replacement [`TableId`]).
pub(super) fn exec_alter_table_in_txn(
    txn: &mut Txn<'_>,
    table: &rizzdb_core::ParsedObjectName,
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
            let canonical = rizzdb_core::ObjectName::new(def.name.schema(), new_name);
            if canonical != def.name
                && (txn.table(&canonical).is_ok()
                    || txn.view(&canonical).is_some()
                    || txn.sequence_def(&canonical).is_some())
            {
                return Err(Error::TableExists {
                    name: canonical.display_sql(),
                });
            }
            txn.rename_table(table_id, new_name)?;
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
            validate_table_checks(&preview)?;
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
            let dep_checks: Vec<String> = def
                .constraints
                .checks
                .iter()
                .enumerate()
                .filter(|(_, chk)| chk.expr.references_column(cid))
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
            let bound_expr = {
                let cat = crate::reader::ReaderCatalog(&*txn);
                bind_and_validate_default_expr(
                    &cat,
                    &def.columns[cid.index()],
                    def.constraints.type_bounds.get(&cid).copied(),
                    expr,
                    stmt.get(),
                )?
            };
            txn.set_column_default(table_id, cid, bound_expr)?;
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

pub(super) fn ensure_not_identity(
    txn: &Txn<'_>,
    def: &TableDef,
    cid: ColumnId,
    action: &str,
) -> Result<()> {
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

pub(super) fn constraint_name_exists(txn: &Txn<'_>, def: &TableDef, name: &str) -> bool {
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
