//! The statements the query engine (`rizzdb-exec`) runs: a `SELECT` through its plan cache,
//! an `INSERT`, `UPDATE` or `DELETE` planned once per prepared statement, and `EXPLAIN`.

use std::sync::{Arc, Mutex};

use rizzdb_core::result::ResultSet;
use rizzdb_core::{CatalogVersion, DataType, Error, Result, Value};
use rizzdb_exec::cache::{Cached, PlanCache, PlanKey};

use super::{SqlResult, pg_catalog};
use crate::reader::{Reader, ReaderCatalog};
use rizzdb_sql::{Parsed, StatementKind};

/// Plans each engine instance keeps in its plan cache.
const PLAN_CACHE_ENTRIES: usize = 4096;

/// Per-engine SQL plan and write-shape caches (`docs/internals/query-execution.md`).
struct EngineSqlCaches {
    plans: PlanCache,
    write_shapes: super::write_template::WriteShapeCache,
}

impl EngineSqlCaches {
    fn new(hash_seed: (u64, u64)) -> Self {
        Self {
            plans: PlanCache::with_seed(PLAN_CACHE_ENTRIES, hash_seed),
            write_shapes: super::write_template::WriteShapeCache::new(),
        }
    }
}

fn caches_of<'a>(txn: &'a rizzdb_txn::Txn<'_>) -> Option<&'a EngineSqlCaches> {
    let seed = txn.engine_hash_seed();
    txn.sql_caches(|| EngineSqlCaches::new(seed))
}

/// A prepared statement's last plan with what it was planned under, so running the statement
/// again skips the plan cache's lookup.
#[derive(Clone, Default)]
pub(super) struct Memo(Arc<Mutex<Option<Memoized>>>);

struct Memoized {
    engine_id: u64,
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
    /// `f` over the memoized plan when it is the plan of `engine_id`, `version`, and `params`'
    /// effective types.
    fn with<R>(
        &self,
        engine_id: u64,
        version: CatalogVersion,
        params: &[Value],
        declared: &[Option<DataType>],
        f: impl FnOnce(&Cached) -> R,
    ) -> Option<R> {
        let memo = self.0.try_lock().ok()?;
        let m = memo.as_ref()?;
        let keys = effective_key_types(params, declared);
        (m.engine_id == engine_id && m.version == version && m.params == keys).then(|| f(&m.plan))
    }

    fn set(&self, engine_id: u64, version: CatalogVersion, params: Vec<DataType>, plan: Cached) {
        if let Ok(mut memo) = self.0.try_lock() {
            *memo = Some(Memoized {
                engine_id,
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

/// Merges declared parameter types (e.g., from `PREPARE` or Extended `Parse`) with value-inferred
/// hints so explicit types take precedence for `NULL` / untyped text while concrete `Decimal`
/// values preserve their runtime scale (which travels with the value on the wire).
pub(super) fn effective_param_hints(
    params: &[Value],
    declared: &[Option<DataType>],
) -> Vec<Option<DataType>> {
    let n = params.len().max(declared.len());
    (0..n)
        .map(|i| {
            match (
                declared.get(i).copied().flatten(),
                params.get(i).and_then(hint),
            ) {
                (Some(d), Some(val_dt)) if d.pg_oid() == val_dt.pg_oid() => Some(val_dt),
                (Some(d), _) => Some(d),
                (None, h) => h,
            }
        })
        .collect()
}

fn effective_key_types(params: &[Value], declared: &[Option<DataType>]) -> Vec<DataType> {
    let n = params.len().max(declared.len());
    (0..n)
        .map(|i| {
            match (
                declared.get(i).copied().flatten(),
                params.get(i).and_then(hint),
            ) {
                (Some(d), Some(val_dt)) if d.pg_oid() == val_dt.pg_oid() => val_dt,
                (Some(d), _) => d,
                (None, Some(h)) => h,
                (None, None) => params.get(i).map_or(DataType::Text, key_type),
            }
        })
        .collect()
}

fn hint(v: &Value) -> Option<DataType> {
    match v {
        Value::Null | Value::Text(_) => None,
        v => DataType::of_literal(v),
    }
}

/// The error of a statement the engine does not run.
fn not_covered() -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: "this statement shape is not supported".to_owned(),
    }
}

/// The transaction `reader` reads.
pub(super) fn txn_of(reader: &impl Reader) -> Result<&rizzdb_txn::Txn<'_>> {
    reader.as_txn().ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: "a statement runs in a transaction".to_owned(),
    })
}

/// The catalog version plans of `txn` are kept under; `None` while it holds uncommitted DDL
/// or when a non-default `search_path` / multi-schema environment is active, when a plan is
/// made for the one run (`docs/internals/query-execution.md`).
fn version_of(txn: &rizzdb_txn::Txn<'_>) -> Option<CatalogVersion> {
    let ver = rizzdb_exec::storage::Storage::plan_catalog_version(txn)?;
    if !txn.live_schemas().is_empty() {
        return None;
    }
    let shared = txn.statement();
    if let Some(stmt) = crate::Statement::of(&shared) {
        let sp = stmt.search_path();
        let is_default_sp = matches!(sp, [s] if s == "public")
            || matches!(sp, [u, p] if u == "$user" && p == "public");
        if !is_default_sp {
            return None;
        }
    }
    Some(ver)
}

/// Runs the `SELECT` `stmt` (of text `text`) with `params`. `memo` keeps the plan of a
/// prepared statement.
pub(super) fn select(
    reader: &impl Reader,
    memo: Option<&Memo>,
    text: &Arc<str>,
    stmt: &Parsed,
    params: &[Value],
    declared: &[Option<DataType>],
) -> Result<ResultSet> {
    let txn = txn_of(reader)?;
    let engine_id = txn.engine_id();
    let version = version_of(txn);
    // The memoized plan runs under the memo's lock: no reference count per execution.
    let run = |plan: &Cached| match plan.as_deref() {
        Some(p) => execute(reader, txn, p, params),
        None => Err(not_covered()),
    };
    if let Some(out) =
        version.and_then(|v| memo.and_then(|m| m.with(engine_id, v, params, declared, run)))
    {
        return out;
    }
    let plan = plan_of(reader, txn, memo, text, stmt, params, declared, version)?;
    run(&plan)
}

/// The plan of `stmt`, from the engine's plan cache, planned on a miss and kept in `memo`.
#[allow(clippy::too_many_arguments)]
fn plan_of(
    reader: &impl Reader,
    txn: &rizzdb_txn::Txn<'_>,
    memo: Option<&Memo>,
    text: &Arc<str>,
    stmt: &Parsed,
    params: &[Value],
    declared: &[Option<DataType>],
    version: Option<CatalogVersion>,
) -> Result<Cached> {
    let Some(version) = version else {
        return rizzdb_core::profile::timed(rizzdb_core::profile::Phase::Plan, || {
            prepare(reader, stmt, params, declared)
        });
    };
    let plan = rizzdb_core::profile::timed(rizzdb_core::profile::Phase::Plan, || {
        lookup(reader, txn, text, stmt, params, declared, version)
    })?;
    if let Some(m) = memo {
        m.set(
            txn.engine_id(),
            version,
            effective_key_types(params, declared),
            plan.clone(),
        );
    }
    Ok(plan)
}

/// Runs the `SELECT` `stmt` with `params`, handing `sink` its columns and then each batch as
/// it comes; the number of rows.
pub(super) fn stream(
    reader: &impl Reader,
    memo: Option<&Memo>,
    text: &Arc<str>,
    stmt: &Parsed,
    params: &[Value],
    declared: &[Option<DataType>],
    mut sink: impl FnMut(super::StreamItem<'_>) -> Result<()>,
) -> Result<usize> {
    let txn = txn_of(reader)?;
    let engine_id = txn.engine_id();
    let version = version_of(txn);
    let plan = match version
        .and_then(|v| memo.and_then(|m| m.with(engine_id, v, params, declared, Clone::clone)))
    {
        Some(plan) => plan,
        None => plan_of(reader, txn, memo, text, stmt, params, declared, version)?,
    };
    let plan = plan.ok_or_else(not_covered)?;
    let params = plan.bind_params(params)?;
    with_ctx(reader, txn, &plan, |ctx, storage| {
        sink(super::StreamItem::Columns(plan.columns()))?;
        let mut total = 0;
        for batch in plan.execute(&params, ctx, storage)? {
            let batch = batch?;
            if !batch.is_empty() {
                total += batch.len();
                sink(super::StreamItem::Batch(batch))?;
            }
        }
        Ok(total)
    })
}

fn execute(
    reader: &impl Reader,
    txn: &rizzdb_txn::Txn,
    plan: &rizzdb_exec::Prepared,
    params: &[Value],
) -> Result<ResultSet> {
    with_ctx(reader, txn, plan, |ctx, storage| {
        let res = rizzdb_core::ctx::Resources::statement(ctx);
        let Some(statement) = crate::Statement::of(&res).filter(|s| s.capturing()) else {
            return plan.execute_all(params, ctx, storage);
        };
        let (text, line) = plan.explain(params, ctx, storage)?;
        let (rs, profile) =
            rizzdb_core::profile::capture(|| plan.execute_all(params, ctx, storage));
        let fetched = profile.counter(rizzdb_core::profile::Counter::RowsFetched);
        statement.record_plan(line, text, fetched);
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
    let mut ctx = rizzdb_exec::ctx::QueryCtx::over(txn.statement())
        .with_clock(crate::budget::system_utc_micros);
    if plan.calls_catalog() {
        let snap = pg_catalog::CatalogFnSnapshot::of(reader);
        ctx = ctx.with_catalog_funcs(super::catalog_funcs::snapshot_funcs(snap));
    }
    let storage = super::catalog_storage::CatalogStorage::new(reader, txn);
    f(&ctx, &storage)
}

/// The `EXPLAIN` text of the `SELECT` `stmt` with `params` (docs/internals/query-execution.md).
pub(super) fn explain(
    reader: &impl Reader,
    stmt: &Parsed,
    params: &[Value],
    declared: &[Option<DataType>],
) -> Result<String> {
    let txn = txn_of(reader)?;
    let cat = pg_catalog::CatalogReader::new(reader);
    let hints = effective_param_hints(params, declared);
    let parsed = stmt.with_param_count(hints.len());
    let bound = rizzdb_sql::bind(&parsed, &ReaderCatalog(&cat), &hints)?;
    let plan = rizzdb_exec::prepare(&bound)?.ok_or_else(not_covered)?;
    let params = plan.bind_params(params)?;
    with_ctx(reader, txn, &plan, |ctx, storage| {
        plan.explain(params.values(), ctx, storage)
            .map(|(text, _)| text)
    })
}

/// The plan of `stmt` from the engine's plan cache, planned and cached on a miss.
fn lookup(
    reader: &impl Reader,
    txn: &rizzdb_txn::Txn<'_>,
    text: &Arc<str>,
    stmt: &Parsed,
    params: &[Value],
    declared: &[Option<DataType>],
    version: CatalogVersion,
) -> Result<Cached> {
    if text.len() > rizzdb_exec::cache::MAX_PLAN_CACHE_SQL_BYTES {
        return prepare(reader, stmt, params, declared);
    }
    let key = PlanKey {
        text: text.clone(),
        params: effective_key_types(params, declared),
        version,
    };
    let caches = caches_of(txn);
    if let Some(plan) = caches.and_then(|c| c.plans.get(&key)) {
        return Ok(plan);
    }
    let prepared = prepare(reader, stmt, params, declared)?;
    if let Some(c) = caches {
        c.plans.insert(key, prepared.clone());
    }
    Ok(prepared)
}

/// The plan of `stmt` for `params`' types, bound against `reader`'s catalog.
fn prepare(
    reader: &impl Reader,
    stmt: &Parsed,
    params: &[Value],
    declared: &[Option<DataType>],
) -> Result<Cached> {
    let hints = effective_param_hints(params, declared);
    let cat = pg_catalog::CatalogReader::new(reader);
    let parsed = stmt.with_param_count(hints.len());
    let bound = rizzdb_sql::bind(&parsed, &ReaderCatalog(&cat), &hints)?;
    Ok(rizzdb_exec::prepare(&bound)?.map(Arc::new))
}

/// A prepared write's last plan (`None`: not covered) with the engine, catalog version, and
/// parameter types it was planned under.
#[derive(Clone, Default)]
pub(super) struct WriteMemo(Arc<Mutex<Option<WriteMemoized>>>);

struct WriteMemoized {
    engine_id: u64,
    version: CatalogVersion,
    params: Vec<DataType>,
    plan: Option<Arc<rizzdb_exec::PreparedWrite>>,
}

impl std::fmt::Debug for WriteMemo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WriteMemo")
    }
}

/// Runs the write `stmt` with `params` in `txn`. Its writes stand only if it succeeds: the
/// caller rolls a failed statement back.
pub(super) fn write(
    txn: &mut rizzdb_txn::Txn<'_>,
    stmt: &Parsed,
    params: &[Value],
    declared: &[Option<DataType>],
    memo: Option<&WriteMemo>,
) -> Result<SqlResult> {
    let engine_id = txn.engine_id();
    let Some(version) = version_of(txn) else {
        let plan = plan_write(txn, stmt, params, declared)?.ok_or_else(not_covered)?;
        return run_write(&plan, params, txn);
    };
    let key = effective_key_types(params, declared);
    let cached = memo.as_ref().and_then(|m| {
        let m = m.0.try_lock().ok()?;
        let m = m.as_ref()?;
        (m.engine_id == engine_id && m.version == version && m.params == key)
            .then(|| m.plan.clone())
    });
    if memo.is_none()
        && declared.is_empty()
        && let Some((plan, all)) = caches_of(txn).and_then(|c| {
            c.write_shapes
                .plan(txn, stmt, params, version, hint, admitted)
        })
    {
        return run_write(&plan, &all, txn);
    }
    let plan = match cached {
        Some(plan) => plan,
        None => {
            let plan = rizzdb_core::profile::timed(rizzdb_core::profile::Phase::Plan, || {
                plan_write(txn, stmt, params, declared)
            });
            let plan = plan?;
            if let Some(m) = &memo
                && let Ok(mut m) = m.0.try_lock()
            {
                *m = Some(WriteMemoized {
                    engine_id,
                    version,
                    params: key,
                    plan: plan.clone(),
                });
            }
            plan
        }
    }
    .ok_or_else(not_covered)?;
    run_write(&plan, params, txn)
}

fn run_write(
    plan: &rizzdb_exec::PreparedWrite,
    params: &[Value],
    txn: &mut rizzdb_txn::Txn<'_>,
) -> Result<SqlResult> {
    // A write enters a statement when it has none: defaults and checks evaluated through the
    // transaction read the same statement time as the plan.
    let _entered = crate::budget::ensure(txn);
    let mut ctx = rizzdb_exec::ctx::QueryCtx::over(txn.statement());
    let needs_catalog = plan.calls_catalog()
        || (plan.may_trigger_parent_fk()
            && txn.any_live_table(|d| {
                d.constraints.foreign_keys.iter().any(|fk| {
                    matches!(fk.on_delete, rizzdb_core::ForeignKeyAction::SetDefault)
                        || matches!(fk.on_update, rizzdb_core::ForeignKeyAction::SetDefault)
                })
            }));
    if needs_catalog {
        let snap = pg_catalog::CatalogFnSnapshot::of(&*txn);
        ctx = ctx.with_catalog_funcs(super::catalog_funcs::snapshot_funcs(snap));
    }
    plan.execute(params, &ctx, txn).map(|r| match r.returning {
        Some(rs) => SqlResult::Query(rs),
        None => SqlResult::Affected(r.affected),
    })
}

/// Whether the engine runs the write `p`: a write reads the transaction's tables, not the
/// catalog views.
fn admitted(p: &rizzdb_exec::PreparedWrite) -> bool {
    !p.tables().any(pg_catalog::CatalogView::is_view)
}

fn plan_write(
    txn: &rizzdb_txn::Txn<'_>,
    stmt: &Parsed,
    params: &[Value],
    declared: &[Option<DataType>],
) -> Result<Option<Arc<rizzdb_exec::PreparedWrite>>> {
    if !matches!(
        stmt.kind(),
        StatementKind::Insert | StatementKind::Update | StatementKind::Delete
    ) {
        return Ok(None);
    }
    let cat = pg_catalog::CatalogReader::new(txn);
    let hints = effective_param_hints(params, declared);
    let parsed = stmt.with_param_count(hints.len());
    let mut bound = rizzdb_sql::bind(&parsed, &ReaderCatalog(&cat), &hints)?;
    enforce_identity_rules(txn, &mut bound)?;
    Ok(rizzdb_exec::prepare_write(bound, txn)?
        .filter(admitted)
        .map(Arc::new))
}

pub(super) fn enforce_identity_rules(
    txn: &rizzdb_txn::Txn<'_>,
    bound: &mut rizzdb_sql::BoundStatement,
) -> Result<()> {
    match bound {
        rizzdb_sql::BoundStatement::Insert(ins) => {
            let seqs = txn.live_sequences();
            let mut always_cols = Vec::new();
            let mut any_identity_cols = Vec::new();
            for seq in &seqs {
                if let Some(kind) = seq.identity
                    && let Some((cid, col)) = ins
                        .def
                        .live_columns()
                        .find(|(cid, c)| seq.is_owned_by(ins.def.id, *cid, &ins.def.name, &c.name))
                {
                    any_identity_cols.push((cid, col.name.clone()));
                    if kind == rizzdb_core::IdentityKind::Always {
                        always_cols.push((cid, col.name.clone()));
                    }
                }
            }
            if any_identity_cols.is_empty() {
                return Ok(());
            }
            if ins.overriding == Some(rizzdb_sql::OverridingKind::User) {
                match &mut ins.source {
                    rizzdb_sql::BoundInsertSource::Values(rows) => {
                        for (pos, &slot) in ins.slots.iter().enumerate() {
                            if any_identity_cols.iter().any(|(cid, _)| *cid == slot) {
                                for row in rows.iter_mut() {
                                    if let Some(cell) = row.get_mut(pos) {
                                        *cell = rizzdb_sql::BoundAssign::Default(None);
                                    }
                                }
                            }
                        }
                    }
                    rizzdb_sql::BoundInsertSource::Select(_) => {
                        for &slot in &ins.slots {
                            if any_identity_cols.iter().any(|(cid, _)| *cid == slot)
                                && !ins.overridden_slots.contains(&slot)
                            {
                                ins.overridden_slots.push(slot);
                            }
                        }
                    }
                }
            } else if ins.overriding != Some(rizzdb_sql::OverridingKind::System)
                && !always_cols.is_empty()
            {
                for (pos, &slot) in ins.slots.iter().enumerate() {
                    if let Some((_, col_name)) = always_cols.iter().find(|(cid, _)| *cid == slot) {
                        let violates = match &ins.source {
                            rizzdb_sql::BoundInsertSource::Values(rows) => rows.iter().any(|r| {
                                r.get(pos).is_some_and(|a| {
                                    !matches!(a, rizzdb_sql::BoundAssign::Default(_))
                                })
                            }),
                            rizzdb_sql::BoundInsertSource::Select(_) => true,
                        };
                        if violates {
                            return Err(Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::GeneratedAlways,
                                message: format!(
                                    "cannot insert a non-DEFAULT value into column \"{col_name}\""
                                ),
                            });
                        }
                    }
                }
            }
            // `ON CONFLICT DO UPDATE` follows the same `GENERATED ALWAYS` rule as `UPDATE`,
            // regardless of any `OVERRIDING` clause on the `INSERT`.
            if !always_cols.is_empty()
                && let Some(oc) = &ins.on_conflict
                && let Some((assigns, _)) = &oc.update
            {
                for (target_cid, assign) in assigns {
                    if let Some((_, col_name)) =
                        always_cols.iter().find(|(cid, _)| cid == target_cid)
                        && !matches!(assign, rizzdb_sql::BoundAssign::Default(_))
                    {
                        return Err(Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::GeneratedAlways,
                            message: format!(
                                "column \"{col_name}\" can only be updated to DEFAULT"
                            ),
                        });
                    }
                }
            }
            Ok(())
        }
        rizzdb_sql::BoundStatement::Update(upd) => {
            let seqs = txn.live_sequences();
            for seq in &seqs {
                if seq.identity == Some(rizzdb_core::IdentityKind::Always)
                    && let Some((cid, col)) = upd
                        .def
                        .live_columns()
                        .find(|(cid, c)| seq.is_owned_by(upd.def.id, *cid, &upd.def.name, &c.name))
                {
                    for (target_cid, assign) in &upd.assignments {
                        if *target_cid == cid
                            && !matches!(assign, rizzdb_sql::BoundAssign::Default(_))
                        {
                            return Err(Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::GeneratedAlways,
                                message: format!(
                                    "column \"{}\" can only be updated to DEFAULT",
                                    col.name
                                ),
                            });
                        }
                    }
                    for ma in &upd.multi_assignments {
                        if ma.columns.contains(&cid) {
                            return Err(Error::InvalidQuery {
                                kind: rizzdb_core::QueryErrorKind::GeneratedAlways,
                                message: format!(
                                    "column \"{}\" can only be updated to DEFAULT",
                                    col.name
                                ),
                            });
                        }
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
