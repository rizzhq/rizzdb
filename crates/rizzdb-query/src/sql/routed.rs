//! Routing to the new engine for measurement: with `RIZZDB_ENGINE=new`, a `SELECT` the new
//! engine (`rizzdb-exec`) covers runs on it, through its plan cache, and so does a covered
//! `INSERT`, `UPDATE` or `DELETE` (planned once per prepared statement); the rest, and every
//! statement without the variable, run on the old engine.

use std::sync::{Arc, Mutex, OnceLock};

use rizzdb_core::result::ResultSet;
use rizzdb_core::{CatalogVersion, DataType, Result, Value};
use rizzdb_exec::cache::{Cached, PlanCache, PlanKey};

use super::{SqlResult, Statement, pg_catalog};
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
    /// `f` over the memoized plan when it is the plan of `version` and `params`' types.
    fn with<R>(
        &self,
        version: CatalogVersion,
        params: &[Value],
        f: impl FnOnce(&Cached) -> R,
    ) -> Option<R> {
        let memo = self.0.try_lock().ok()?;
        let m = memo.as_ref()?;
        (m.version == version && m.params.iter().copied().eq(params.iter().map(key_type)))
            .then(|| f(&m.plan))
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
    // The memoized plan runs under the memo's lock: no reference count per execution.
    let run = |plan: &Cached| plan.as_deref().map(|p| execute(reader, txn, p, params));
    if let Some(out) = memo.and_then(|m| m.with(version, params, run)) {
        return out;
    }
    let plan = rizzdb_core::profile::timed(rizzdb_core::profile::Phase::Plan, || {
        lookup(reader, text, stmt, params, version)
    });
    let plan = match plan {
        Ok(plan) => plan,
        Err(e) => return Some(Err(e)),
    };
    if let Some(m) = memo {
        m.set(version, params.iter().map(key_type).collect(), plan.clone());
    }
    run(&plan)
}

fn execute(
    reader: &impl Reader,
    txn: &rizzdb_txn::Txn,
    plan: &rizzdb_exec::Prepared,
    params: &[Value],
) -> Result<ResultSet> {
    with_ctx(reader, txn, plan, |ctx, storage| {
        if !super::capturing_plans() {
            return plan.execute_all(params, ctx, storage);
        }
        let (text, line) = plan.explain(params, ctx, storage)?;
        super::record_routed_plan(line, text);
        let (rs, profile) =
            rizzdb_core::profile::capture(|| plan.execute_all(params, ctx, storage));
        super::record_rows_fetched(profile.counter(rizzdb_core::profile::Counter::RowsFetched));
        rs
    })
}

/// `f` with the context and storage `plan` runs with on `reader`.
fn with_ctx<R>(
    reader: &impl Reader,
    txn: &rizzdb_txn::Txn,
    plan: &rizzdb_exec::Prepared,
    f: impl FnOnce(&rizzdb_exec::ctx::QueryCtx, &dyn rizzdb_exec::storage::Storage) -> R,
) -> R {
    let limit = crate::budget::remaining_bytes().unwrap_or(usize::MAX);
    let mut ctx =
        rizzdb_exec::ctx::QueryCtx::with_clock(limit, super::expr_eval::current_stmt_utc_micros)
            .with_cancel_check(crate::budget::check_cancel);
    if plan.calls_catalog() {
        let snap = pg_catalog::CatalogFnSnapshot::of(reader);
        ctx = ctx.with_catalog_funcs(super::catalog_funcs::snapshot_funcs(snap));
    }
    let storage = super::catalog_storage::CatalogStorage::new(reader, txn);
    f(&ctx, &storage)
}

/// The `EXPLAIN` text of the `SELECT` `stmt` on the new engine (ADR-0086); `None` when
/// routing is off or the new engine does not cover it on this reader.
pub(super) fn explain(reader: &impl Reader, stmt: &Statement) -> Option<Result<String>> {
    if !on() {
        return None;
    }
    let txn = reader.as_txn()?;
    let plan = (|| {
        let cat = pg_catalog::CatalogReader::new(reader);
        let parsed = rizzdb_sql::Parsed::from_ast(stmt.clone(), 0);
        let bound = rizzdb_sql::bind(&parsed, &ReaderCatalog(&cat), &[])?;
        rizzdb_exec::prepare(&bound)
    })();
    let plan = match plan {
        Ok(plan) => plan?,
        Err(e) => return Some(Err(e)),
    };
    Some(with_ctx(reader, txn, &plan, |ctx, storage| {
        plan.explain(&[], ctx, storage).map(|(text, _)| text)
    }))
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
    let prepared = prepared.map(Arc::new);
    cache().insert(key, prepared.clone());
    Ok(prepared)
}

/// A prepared write's last plan (`None`: not covered) with the catalog version and parameter
/// types it was planned under.
#[derive(Clone, Default)]
pub(super) struct WriteMemo(Arc<Mutex<Option<WriteMemoized>>>);

struct WriteMemoized {
    version: CatalogVersion,
    params: Vec<DataType>,
    plan: Option<Arc<rizzdb_exec::PreparedWrite>>,
}

impl std::fmt::Debug for WriteMemo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WriteMemo")
    }
}

thread_local! {
    /// The memo of the prepared statement this thread is executing.
    static CURRENT: std::cell::RefCell<Option<WriteMemo>> = const { std::cell::RefCell::new(None) };
}

impl WriteMemo {
    /// Runs `f` with this memo as the executing statement's.
    pub(super) fn enter<T>(&self, f: impl FnOnce() -> T) -> T {
        if !on() {
            return f();
        }
        let prev = CURRENT.with(|c| c.replace(Some(self.clone())));
        let out = f();
        CURRENT.with(|c| *c.borrow_mut() = prev);
        out
    }
}

/// Runs the write `stmt` with `params` on the new engine in `txn`; `None` when routing is off
/// or the new engine does not cover it. Its writes stand only if it succeeds: the caller rolls
/// a failed statement back.
pub(super) fn write(
    txn: &mut rizzdb_txn::Txn<'_>,
    stmt: &Statement,
    params: &[Value],
) -> Option<Result<SqlResult>> {
    if !on() {
        return None;
    }
    let version = rizzdb_exec::storage::Storage::plan_catalog_version(&*txn)?;
    let memo = CURRENT.with(|c| c.borrow().clone());
    let key: Vec<DataType> = params.iter().map(key_type).collect();
    let cached = memo.as_ref().and_then(|m| {
        let m = m.0.try_lock().ok()?;
        let m = m.as_ref()?;
        (m.version == version && m.params == key).then(|| m.plan.clone())
    });
    if memo.is_none()
        && let Some((plan, all)) =
            super::write_template::plan(txn, stmt, params, version, hint, admitted)
    {
        return Some(run_write(&plan, &all, txn));
    }
    let plan = match cached {
        Some(plan) => plan,
        None => {
            let plan = rizzdb_core::profile::timed(rizzdb_core::profile::Phase::Plan, || {
                plan_write(txn, stmt, params)
            });
            let plan = match plan {
                Ok(plan) => plan,
                Err(e) => return Some(Err(e)),
            };
            if let Some(m) = &memo
                && let Ok(mut m) = m.0.try_lock()
            {
                *m = Some(WriteMemoized {
                    version,
                    params: key,
                    plan: plan.clone(),
                });
            }
            plan
        }
    }?;
    Some(run_write(&plan, params, txn))
}

fn run_write(
    plan: &rizzdb_exec::PreparedWrite,
    params: &[Value],
    txn: &mut rizzdb_txn::Txn<'_>,
) -> Result<SqlResult> {
    let _clock = super::expr_eval::StatementClockGuard::enter();
    let limit = crate::budget::remaining_bytes().unwrap_or(usize::MAX);
    let ctx =
        rizzdb_exec::ctx::QueryCtx::with_clock(limit, super::expr_eval::current_stmt_utc_micros)
            .with_cancel_check(crate::budget::check_cancel);
    plan.execute(params, &ctx, txn).map(|r| match r.returning {
        Some(rs) => SqlResult::Query(rs),
        None => SqlResult::Affected(r.affected),
    })
}

/// Whether the route runs the write `p`: a write reads the transaction alone, with no catalog
/// views or catalog functions.
fn admitted(p: &rizzdb_exec::PreparedWrite) -> bool {
    !p.calls_catalog() && !p.tables().any(pg_catalog::CatalogView::is_view)
}

fn plan_write(
    txn: &rizzdb_txn::Txn<'_>,
    stmt: &Statement,
    params: &[Value],
) -> Result<Option<Arc<rizzdb_exec::PreparedWrite>>> {
    if !matches!(
        stmt,
        Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. }
    ) {
        return Ok(None);
    }
    let cat = pg_catalog::CatalogReader::new(txn);
    let parsed = rizzdb_sql::Parsed::from_ast(stmt.clone(), params.len());
    let bound = rizzdb_sql::bind(&parsed, &ReaderCatalog(&cat), &param_hints(params))?;
    Ok(rizzdb_exec::prepare_write(bound, txn)?
        .filter(admitted)
        .map(Arc::new))
}
