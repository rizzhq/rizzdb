//! Shared schema-scoped index lookup helpers for DDL and `COMMENT ON`.

use rizzdb_core::{Error, IndexDef, ParsedObjectName, QueryErrorKind, Result, TableDef};
use rizzdb_txn::Txn;

use crate::SqlResult;

use super::constraints::check_drop_index_fks;
use super::ddl::active_search_path;

/// Resolves a live index by optionally schema-qualified name (`schema.idx` or `idx` via
/// `search_path`), returning its owning table and index definitions.
pub(super) fn resolve_live_index_with_table(
    txn: &Txn<'_>,
    name: &ParsedObjectName,
    sp: &[String],
) -> Option<(TableDef, IndexDef)> {
    let ix_id = txn.resolve_index(name, sp)?;
    for def in txn.live_tables() {
        if let Some(ix) = txn.indexes_of(def.id).into_iter().find(|ix| ix.id == ix_id) {
            return Some((def, ix));
        }
    }
    None
}

/// Executes `DROP INDEX [IF EXISTS] [schema.]name [CASCADE | RESTRICT]` inside an active transaction.
pub(super) fn exec_drop_index_in_txn(
    txn: &mut Txn<'_>,
    name: &ParsedObjectName,
    if_exists: bool,
    cascade: bool,
) -> Result<SqlResult> {
    let sp = active_search_path(txn);
    let idx_id = txn.resolve_index(name, &sp);
    let Some(idx_id) = idx_id else {
        if if_exists {
            return Ok(SqlResult::Ddl);
        }
        return Err(Error::InvalidQuery {
            kind: QueryErrorKind::UndefinedObject,
            message: format!("index \"{}\" does not exist", name.display_sql()),
        });
    };
    check_drop_index_fks(txn, idx_id, cascade)?;
    txn.drop_index(idx_id)?;
    Ok(SqlResult::Ddl)
}
