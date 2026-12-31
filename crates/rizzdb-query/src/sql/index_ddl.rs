//! Shared schema-scoped index naming and lookup helpers for DDL and `COMMENT ON`.

use rizzdb_core::{Error, IndexDef, QueryErrorKind, Result, TableDef};
use rizzdb_txn::Txn;

use crate::SqlResult;

use super::constraints::check_drop_index_fks;
use super::ddl::active_search_path;

/// Scopes a bare index or constraint name to the owning table's schema (`public` stays bare,
/// custom schemas become `"{schema}.{bare}"`), matching `pg_catalog::bare_index_name`.
pub(super) fn schema_index_name(table_name: &str, bare_idx: &str) -> String {
    let (schema, _) = rizzdb_core::split_schema_name(table_name);
    rizzdb_core::make_schema_key(schema, bare_idx)
}

/// Resolves a live index by optionally schema-qualified name (`schema.idx` or `idx` via
/// `search_path`), returning its owning table and index definitions.
pub(super) fn resolve_live_index_with_table(
    txn: &Txn<'_>,
    raw: &str,
    sp: &[String],
) -> Option<(TableDef, IndexDef)> {
    let tables = txn.live_tables();
    let match_in_schema = |sch: &str, needle: &str| -> Option<(TableDef, IndexDef)> {
        for def in &tables {
            let (def_sch, _) = rizzdb_core::split_schema_name(&def.name);
            if !def_sch.eq_ignore_ascii_case(sch) {
                continue;
            }
            let indexes = txn.indexes_of(def.id);
            if let Some(ix) = indexes
                .iter()
                .find(|ix| super::pg_catalog::bare_index_name(def_sch, &ix.name) == needle)
                .or_else(|| indexes.iter().find(|ix| ix.name == needle))
            {
                return Some((def.clone(), ix.clone()));
            }
        }
        None
    };
    if let Some((sch, bare)) = raw.split_once('.') {
        return match_in_schema(sch, bare);
    }
    for entry in sp {
        let sch = if entry == "$user" { "rizzdb" } else { entry };
        if let Some(found) = match_in_schema(sch, raw) {
            return Some(found);
        }
    }
    None
}

/// Executes `DROP INDEX [IF EXISTS] [schema.]name` inside an active transaction.
pub(super) fn exec_drop_index_in_txn(
    txn: &mut Txn<'_>,
    name: &str,
    if_exists: bool,
) -> Result<SqlResult> {
    let sp = active_search_path(txn);
    let idx_id = resolve_live_index_with_table(txn, name, &sp).map(|(_, ix)| ix.id);
    let Some(idx_id) = idx_id else {
        if if_exists {
            return Ok(SqlResult::Ddl);
        }
        return Err(Error::InvalidQuery {
            kind: QueryErrorKind::UndefinedObject,
            message: format!("index \"{name}\" does not exist"),
        });
    };
    check_drop_index_fks(txn, idx_id)?;
    txn.drop_index(idx_id)?;
    Ok(SqlResult::Ddl)
}
