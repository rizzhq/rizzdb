//! SQL `COMMENT ON ... IS { 'text' | NULL }` execution (`docs/internals/mvcc-and-transactions.md`).

use rizzdb_core::{
    CommentTarget, Error, ParsedObjectName, QueryErrorKind, Result, TableDef, TableId,
};
use rizzdb_sql::utility::CommentObject;
use rizzdb_txn::{ResolvedCatalogObject, Txn};

use super::SqlResult;
use super::ddl::active_search_path;

/// Resolves `target` against `txn`'s active catalog and `search_path`, then stages the comment.
pub(super) fn exec_comment_on(
    txn: &mut Txn<'_>,
    target: &CommentObject,
    comment: Option<&str>,
) -> Result<SqlResult> {
    let resolved = resolve_comment_target(txn, target)?;
    txn.set_comment(resolved, comment.map(str::to_owned))?;
    Ok(SqlResult::Ddl)
}

fn resolve_comment_target(txn: &Txn<'_>, target: &CommentObject) -> Result<CommentTarget> {
    let sp = active_search_path(txn);
    match target {
        CommentObject::Table(raw) => match txn.resolve_catalog_object(raw, &sp) {
            Some(ResolvedCatalogObject::Table { id, .. }) => Ok(CommentTarget::Table(id)),
            Some(ResolvedCatalogObject::View { .. } | ResolvedCatalogObject::Sequence { .. }) => {
                Err(Error::query_error(
                    QueryErrorKind::WrongObjectType,
                    format!("\"{}\" is not a table", raw.display_sql()),
                ))
            }
            None => {
                if find_live_index(txn, raw, &sp).is_some() {
                    return Err(Error::query_error(
                        QueryErrorKind::WrongObjectType,
                        format!("\"{}\" is not a table", raw.display_sql()),
                    ));
                }
                Err(Error::UnknownTableName {
                    name: raw.display_sql(),
                })
            }
        },
        CommentObject::View(raw) => match txn.resolve_catalog_object(raw, &sp) {
            Some(ResolvedCatalogObject::View { def, .. }) => {
                Ok(CommentTarget::View(def.name.clone()))
            }
            Some(ResolvedCatalogObject::Table { .. } | ResolvedCatalogObject::Sequence { .. }) => {
                Err(Error::query_error(
                    QueryErrorKind::WrongObjectType,
                    format!("\"{}\" is not a view", raw.display_sql()),
                ))
            }
            None => {
                if find_live_index(txn, raw, &sp).is_some() {
                    return Err(Error::query_error(
                        QueryErrorKind::WrongObjectType,
                        format!("\"{}\" is not a view", raw.display_sql()),
                    ));
                }
                Err(Error::UnknownTableName {
                    name: raw.display_sql(),
                })
            }
        },
        CommentObject::Column { relation, column } => {
            resolve_column_target(txn, relation, column, &sp)
        }
        CommentObject::Index(raw) => resolve_index_target(txn, raw, &sp),
        CommentObject::Schema(raw) => {
            if !txn.schema_exists(raw) {
                return Err(Error::query_error(
                    QueryErrorKind::InvalidSchemaName,
                    format!("schema \"{raw}\" does not exist"),
                ));
            }
            Ok(CommentTarget::Schema(raw.clone()))
        }
        CommentObject::Type(raw) => {
            let def = txn.resolve_enum(raw, &sp).ok_or_else(|| {
                Error::query_error(
                    QueryErrorKind::UndefinedObject,
                    format!("type \"{}\" does not exist", raw.display_sql()),
                )
            })?;
            Ok(CommentTarget::Enum(def.id))
        }
        CommentObject::Constraint { table, name } => {
            resolve_constraint_target(txn, table, name, &sp)
        }
    }
}

fn resolve_column_target(
    txn: &Txn<'_>,
    relation: &ParsedObjectName,
    column: &str,
    sp: &[String],
) -> Result<CommentTarget> {
    match txn.resolve_catalog_object(relation, sp) {
        Some(ResolvedCatalogObject::Table { id, .. }) => {
            let def = txn.table_def(id)?;
            let cid = def
                .live_column_named(column)
                .ok_or_else(|| Error::UnknownColumnName {
                    name: column.to_owned(),
                })?;
            Ok(CommentTarget::Column {
                table: id,
                column: cid,
            })
        }
        Some(ResolvedCatalogObject::View { def, .. }) => {
            let col_name = def
                .columns
                .iter()
                .find(|(c, _)| c == column)
                .map(|(c, _)| c.clone())
                .ok_or_else(|| Error::UnknownColumnName {
                    name: column.to_owned(),
                })?;
            Ok(CommentTarget::ViewColumn {
                view: def.name.clone(),
                column: col_name,
            })
        }
        Some(ResolvedCatalogObject::Sequence { .. }) => {
            if matches!(column, "last_value" | "log_cnt" | "is_called") {
                Err(Error::query_error(
                    QueryErrorKind::WrongObjectType,
                    format!(
                        "cannot set comment on relation \"{}\"",
                        relation.display_sql()
                    ),
                ))
            } else {
                Err(Error::UnknownColumnName {
                    name: column.to_owned(),
                })
            }
        }
        None => {
            if let Some((def, ix)) =
                super::index_ddl::resolve_live_index_with_table(txn, relation, sp)
            {
                let has_col = match &ix.kind {
                    rizzdb_core::IndexKind::Ordered { keys, .. } => keys.iter().any(|k| {
                        matches!(
                            k,
                            rizzdb_core::IndexKey::Column(cid)
                                if def.columns.get(cid.index()).is_some_and(|c| c.name == column)
                        )
                    }),
                    _ => ix.columns().iter().any(|cid| {
                        def.columns
                            .get(cid.index())
                            .is_some_and(|c| c.name == column)
                    }),
                };
                if has_col {
                    return Err(Error::query_error(
                        QueryErrorKind::WrongObjectType,
                        format!(
                            "cannot set comment on relation \"{}\"",
                            relation.display_sql()
                        ),
                    ));
                }
                return Err(Error::UnknownColumnName {
                    name: column.to_owned(),
                });
            }
            Err(Error::UnknownTableName {
                name: relation.display_sql(),
            })
        }
    }
}

fn resolve_index_target(
    txn: &Txn<'_>,
    raw: &ParsedObjectName,
    sp: &[String],
) -> Result<CommentTarget> {
    if let Some(id) = find_live_index(txn, raw, sp) {
        return Ok(CommentTarget::Index(id));
    }
    if txn.resolve_catalog_object(raw, sp).is_some() {
        return Err(Error::query_error(
            QueryErrorKind::WrongObjectType,
            format!("\"{}\" is not an index", raw.display_sql()),
        ));
    }
    Err(Error::UnknownTableName {
        name: raw.display_sql(),
    })
}

fn find_live_index(
    txn: &Txn<'_>,
    raw: &ParsedObjectName,
    sp: &[String],
) -> Option<rizzdb_core::IndexId> {
    txn.resolve_index(raw, sp)
}

fn resolve_constraint_target(
    txn: &Txn<'_>,
    table: &ParsedObjectName,
    name: &str,
    sp: &[String],
) -> Result<CommentTarget> {
    let tid: TableId = match txn.resolve_catalog_object(table, sp) {
        Some(ResolvedCatalogObject::Table { id, .. }) => id,
        Some(ResolvedCatalogObject::View { def, .. }) => {
            return Err(Error::query_error(
                QueryErrorKind::UndefinedObject,
                format!(
                    "constraint \"{name}\" for table \"{}\" does not exist",
                    def.name.display_sql()
                ),
            ));
        }
        Some(ResolvedCatalogObject::Sequence { name: seq_name, .. }) => {
            return Err(Error::query_error(
                QueryErrorKind::UndefinedObject,
                format!(
                    "constraint \"{name}\" for table \"{}\" does not exist",
                    seq_name.display_sql()
                ),
            ));
        }
        None => {
            if find_live_index(txn, table, sp).is_some() {
                return Err(Error::query_error(
                    QueryErrorKind::WrongObjectType,
                    format!("cannot open relation \"{}\"", table.display_sql()),
                ));
            }
            return Err(Error::UnknownTableName {
                name: table.display_sql(),
            });
        }
    };
    let def = txn.table_def(tid)?;
    let indexes = txn.indexes_of(tid);
    if let Some(canonical) = canonical_constraint_name(&def, &indexes, name) {
        Ok(CommentTarget::Constraint {
            table: tid,
            name: canonical,
        })
    } else {
        Err(Error::query_error(
            QueryErrorKind::UndefinedObject,
            format!(
                "constraint \"{name}\" for table \"{}\" does not exist",
                def.name.display_sql()
            ),
        ))
    }
}

fn canonical_constraint_name(
    def: &TableDef,
    indexes: &[rizzdb_core::IndexDef],
    name: &str,
) -> Option<String> {
    if def.has_primary_key() {
        let pk_name = super::pg_catalog::pk_constraint_name_for(def, indexes);
        if pk_name == name {
            return Some(pk_name);
        }
    }
    if let Some(ix) = super::pg_catalog::find_unique_constraint_index(def, indexes, name, false) {
        return Some(ix.name.clone());
    }
    for k in 0..def.constraints.checks.len() {
        let cname = def.effective_check_name(k);
        if cname == name {
            return Some(cname);
        }
    }
    for fk in &def.constraints.foreign_keys {
        let eff = def.effective_fk_name(fk);
        if eff == name || rizzdb_exec::fk_display_name(def, fk) == name {
            return Some(eff);
        }
    }
    None
}
