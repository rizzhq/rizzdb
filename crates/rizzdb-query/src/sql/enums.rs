//! SQL DDL execution and column type resolution for user-defined `ENUM` types (`docs/internals/sql-and-types.md`).

use rizzdb_core::{ArrayElemType, ColumnDef, DataType, Error, ParsedObjectName, Result, Value};
use rizzdb_sql::utility::{AlterTypeOp, ParsedColumnDef, SqlTypeName};
use rizzdb_txn::Txn;

use super::ddl::{active_search_path, resolve_create_name};

/// Resolves a parsed SQL column/ALTER type (`Builtin` or `UserDefined` enum) against `txn`'s
/// effective `search_path`.
pub(super) fn resolve_sql_type_name(txn: &Txn<'_>, ty: &SqlTypeName) -> Result<DataType> {
    match ty {
        SqlTypeName::Builtin(dt) => Ok(*dt),
        SqlTypeName::UserDefined { name, is_array } => {
            let sp = active_search_path(txn);
            let def = txn.resolve_enum(name, &sp).ok_or_else(|| {
                Error::query_error(
                    rizzdb_core::QueryErrorKind::UndefinedObject,
                    format!("type \"{}\" does not exist", name.display_sql()),
                )
            })?;
            if *is_array {
                Ok(DataType::Array(ArrayElemType::Enum(def.id)))
            } else {
                Ok(DataType::Enum(def.id))
            }
        }
    }
}

/// Resolves a [`ParsedColumnDef`] to a physical [`ColumnDef`].
pub(super) fn resolve_parsed_column(txn: &Txn<'_>, col: &ParsedColumnDef) -> Result<ColumnDef> {
    Ok(ColumnDef {
        name: col.name.clone(),
        data_type: resolve_sql_type_name(txn, &col.data_type)?,
        nullable: col.nullable,
    })
}

/// Executes `CREATE TYPE name AS ENUM (...)` inside `txn`.
pub(super) fn exec_create_type_enum_in_txn(
    txn: &mut Txn<'_>,
    name: &ParsedObjectName,
    labels: &[String],
) -> Result<()> {
    let canonical = resolve_create_name(txn, name)?;
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let _ = txn.create_enum(&canonical, &label_refs)?;
    Ok(())
}

/// Executes `ALTER TYPE name ...` inside `txn`.
pub(super) fn exec_alter_type_in_txn(
    txn: &mut Txn<'_>,
    name: &ParsedObjectName,
    op: &AlterTypeOp,
) -> Result<()> {
    let sp = active_search_path(txn);
    let def = txn.resolve_enum(name, &sp).ok_or_else(|| {
        Error::query_error(
            rizzdb_core::QueryErrorKind::UndefinedObject,
            format!("type \"{}\" does not exist", name.display_sql()),
        )
    })?;
    match op {
        AlterTypeOp::AddValue {
            label,
            if_not_exists,
            placement,
        } => {
            let _ =
                txn.alter_enum_add_value(&def.name, label, placement.clone(), *if_not_exists)?;
        }
        AlterTypeOp::RenameValue {
            old_label,
            new_label,
        } => {
            txn.alter_enum_rename_value(&def.name, old_label, new_label)?;
        }
        AlterTypeOp::RenameTo { new_name } => {
            txn.alter_enum_rename(&def.name, new_name)?;
        }
    }
    Ok(())
}

/// Executes `DROP TYPE [IF EXISTS] name [, ...] [RESTRICT | CASCADE]` inside `txn`.
pub(super) fn exec_drop_types_in_txn(
    txn: &mut Txn<'_>,
    names: &[ParsedObjectName],
    if_exists: bool,
    cascade: bool,
) -> Result<()> {
    let sp = active_search_path(txn);
    for raw in names {
        let Some(def) = txn.resolve_enum(raw, &sp) else {
            if if_exists {
                continue;
            }
            return Err(Error::query_error(
                rizzdb_core::QueryErrorKind::UndefinedObject,
                format!("type \"{}\" does not exist", raw.display_sql()),
            ));
        };
        if cascade {
            let save = txn.savepoint();
            let res = (|| -> Result<()> {
                let id = def.id;
                let mut dep_cols: Vec<(rizzdb_core::TableId, rizzdb_core::ColumnId)> = Vec::new();
                for t in txn.live_tables() {
                    for (idx, col) in t.columns.iter().enumerate() {
                        let cid = rizzdb_core::ColumnId::new(idx as u16);
                        if !t.is_dropped(cid) && col.data_type.enum_type_id() == Some(id) {
                            dep_cols.push((t.id, cid));
                        }
                    }
                }
                for (tid, cid) in dep_cols {
                    let tdef = txn.table_def(tid)?;
                    let cat = crate::reader::ReaderCatalog(&*txn);
                    let dep_checks: Vec<String> = tdef
                        .constraints
                        .checks
                        .iter()
                        .enumerate()
                        .filter(|(_, chk)| {
                            super::ddl::check_reads_column(&cat, &tdef, &chk.expr, cid)
                        })
                        .map(|(i, _)| tdef.effective_check_name(i))
                        .collect();
                    for cname in dep_checks.into_iter().rev() {
                        txn.drop_check_constraint(tid, &cname)?;
                    }
                    super::alter::drop_column_dependent_fks(txn, tid, cid)?;
                }
                let _ = txn.drop_enum(&def.name, if_exists, true)?;
                Ok(())
            })();
            match res {
                Ok(()) => txn.release_savepoint(save),
                Err(e) => {
                    txn.rollback_to(save);
                    return Err(e);
                }
            }
        } else {
            let _ = txn.drop_enum(&def.name, if_exists, false)?;
        }
    }
    Ok(())
}

/// Parses an untyped string literal for assignment to `dt` using `res`'s time zone and enum
/// catalog lookup (`docs/internals/sql-and-types.md`).
pub(super) fn parse_text_for_assignment(
    dt: DataType,
    text: &str,
    res: &dyn rizzdb_core::ctx::Resources,
) -> Result<Value> {
    match dt {
        DataType::Enum(_) | DataType::Array(ArrayElemType::Enum(_)) => {
            dt.parse_pg_text_param_with_enums(text, res.time_zone(), &|id| res.enum_def(id))
        }
        _ => dt.parse_assignment_value_in_tz(text, res.time_zone()),
    }
}
