//! Routing to the new engine for measurement: with `RIZZDB_ENGINE=new`, a `SELECT` the new
//! engine (`rizzdb-exec`) covers runs on it, through its plan cache; the rest, and every
//! statement without the variable, run on the old engine.

use std::sync::{Arc, Mutex, OnceLock};

use rizzdb_core::result::ResultSet;
use rizzdb_core::{CatalogVersion, DataType, Result, Value};
use rizzdb_exec::cache::{Cached, PlanCache, PlanKey};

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

/// A prepared statement's last plan with what it was planned under, so running the statement
/// again skips the plan cache's lookup.
#[derive(Clone, Default)]
pub(super) struct Memo(Arc<Mutex<Option<Memoized>>>);

struct Memoized {
    version: CatalogVersion,
    params: Vec<DataType>,
    plan: Cached,
}

impl std::fmt::Debug for Memo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Memo")
    }
}

impl Memo {
    fn get(&self, version: CatalogVersion, params: &[Value]) -> Option<Cached> {
        let memo = self.0.try_lock().ok()?;
        let m = memo.as_ref()?;
        (m.version == version && m.params.iter().copied().eq(params.iter().map(key_type)))
            .then(|| m.plan.clone())
    }

    fn set(&self, version: CatalogVersion, params: Vec<DataType>, plan: Cached) {
        if let Ok(mut memo) = self.0.try_lock() {
            *memo = Some(Memoized {
                version,
                params,
                plan,
            });
        }
    }
}

/// A parameter's type in a plan's key.
fn key_type(v: &Value) -> DataType {
    hint(v).unwrap_or(DataType::Text)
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
/// or the new engine does not cover it on this reader. `memo` keeps the plan of a prepared
/// statement.
pub(super) fn query(
    reader: &impl Reader,
    memo: Option<&Memo>,
    text: &Arc<str>,
    stmt: &Statement,
    params: &[Value],
) -> Option<Result<ResultSet>> {
    if !on() || !matches!(stmt, Statement::Select(_)) {
        return None;
    }
    let txn = reader.as_txn()?;
    let version = rizzdb_exec::storage::Storage::plan_catalog_version(txn)?;
    let plan = match memo.and_then(|m| m.get(version, params)) {
        Some(plan) => plan,
        None => {
            let plan = match lookup(reader, text, stmt, params, version) {
                Ok(plan) => plan,
                Err(e) => return Some(Err(e)),
            };
            if let Some(m) = memo {
                m.set(version, params.iter().map(key_type).collect(), plan.clone());
            }
            plan
        }
    }?;
    let limit = crate::budget::remaining_bytes().unwrap_or(usize::MAX);
    let ctx =
        rizzdb_exec::ctx::QueryCtx::with_clock(limit, super::expr_eval::current_stmt_utc_micros)
            .with_cancel_check(crate::budget::check_cancel);
    Some(plan.execute_all(params, &ctx, txn))
}

/// The plan of `stmt` from the plan cache, planned and cached on a miss.
fn lookup(
    reader: &impl Reader,
    text: &Arc<str>,
    stmt: &Statement,
    params: &[Value],
    version: CatalogVersion,
) -> Result<Cached> {
    let key = PlanKey {
        text: text.clone(),
        params: params.iter().map(key_type).collect(),
        version,
    };
    if let Some(plan) = cache().get(&key) {
        return Ok(plan);
    }
    let hints = param_hints(params);
    let cat = pg_catalog::CatalogReader::new(reader);
    let parsed = rizzdb_sql::Parsed::from_ast(stmt.clone(), params.len());
    let bound = rizzdb_sql::bind(&parsed, &ReaderCatalog(&cat), &hints)?;
    let prepared = rizzdb_exec::prepare(&bound)?;
    // System tables are not the new engine's scan sources yet.
    let prepared = prepared
        .filter(|p| !p.tables().any(pg_catalog::CatalogView::is_view))
        .map(Arc::new);
    cache().insert(key, prepared.clone());
    Ok(prepared)
}
