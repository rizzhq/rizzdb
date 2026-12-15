//! Routing to the new engine for measurement: with `RIZZDB_ENGINE=new`, a `SELECT` the new
//! engine (`rizzdb-exec`) covers runs on it, through its plan cache; the rest, and every
//! statement without the variable, run on the old engine.

use std::sync::{Arc, OnceLock};

use rizzdb_core::result::ResultSet;
use rizzdb_core::{DataType, Result, Value};
use rizzdb_exec::cache::{PlanCache, PlanKey};

use super::{Statement, pg_catalog};
use crate::reader::{Reader, ReaderCatalog};

/// Plans the route keeps.
const PLAN_CACHE_ENTRIES: usize = 4096;

/// Whether `RIZZDB_ENGINE=new` routes covered statements to the new engine.
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("RIZZDB_ENGINE").is_ok_and(|v| v == "new"))
}

fn cache() -> &'static PlanCache {
    static CACHE: OnceLock<PlanCache> = OnceLock::new();
    CACHE.get_or_init(|| PlanCache::new(PLAN_CACHE_ENTRIES))
}

/// The parameter types values imply (text and NULL untyped, as a client leaves them).
pub(super) fn param_hints(params: &[Value]) -> Vec<Option<DataType>> {
    params.iter().map(hint).collect()
}

fn hint(v: &Value) -> Option<DataType> {
    match v {
        Value::Null | Value::Text(_) => None,
        v => DataType::of_literal(v),
    }
}

/// Runs `stmt` (of text `text`) with `params` on the new engine; `None` when routing is off
/// or the new engine does not cover it on this reader.
pub(super) fn query(
    reader: &impl Reader,
    text: &Arc<str>,
    stmt: &Statement,
    params: &[Value],
) -> Option<Result<ResultSet>> {
    if !on() || !matches!(stmt, Statement::Select(_)) {
        return None;
    }
    let txn = reader.as_txn()?;
    let version = rizzdb_exec::storage::Storage::plan_catalog_version(txn)?;
    let key = PlanKey {
        text: text.clone(),
        params: params
            .iter()
            .map(|v| hint(v).unwrap_or(DataType::Text))
            .collect(),
        version,
    };
    let plan = match cache().get(&key) {
        Some(plan) => plan?,
        None => {
            let hints = param_hints(params);
            let cat = pg_catalog::CatalogReader::new(reader);
            let parsed = rizzdb_sql::Parsed::from_ast(stmt.clone(), params.len());
            let prepared = match rizzdb_sql::bind(&parsed, &ReaderCatalog(&cat), &hints) {
                Ok(bound) => match rizzdb_exec::prepare(&bound) {
                    Ok(p) => p,
                    Err(e) => return Some(Err(e)),
                },
                Err(e) => return Some(Err(e)),
            };
            // System tables are not the new engine's scan sources yet.
            let prepared = prepared
                .filter(|p| !p.tables().any(pg_catalog::CatalogView::is_view))
                .map(Arc::new);
            cache().insert(key, prepared.clone());
            prepared?
        }
    };
    let limit = crate::budget::remaining_bytes().unwrap_or(usize::MAX);
    let ctx = rizzdb_exec::ctx::QueryCtx::new(limit, super::expr_eval::current_stmt_utc_micros())
        .with_cancel_check(crate::budget::check_cancel);
    Some(plan.execute_all(params, &ctx, txn))
}
