//! `WITH` CTE DAGs, shared spillable CTE spools, and expression subqueries (`ADR-0079`).
//!
//! - CTEs are lowered by [`cte::inline_ctes`] into a bounded DAG: single-use non-volatile
//!   default CTEs are inlined by move; multi-use, `MATERIALIZED`, volatile, recursive, or
//!   node-cap-exceeding CTEs are evaluated once into a shared spillable [`CteSpool`].
//! - Non-volatile uncorrelated expression subqueries lower to lazy [`WithInitPlans`] slots
//!   evaluated on first live-row read into [`InitPlanArena`] (with spillable `JoinKind::Semi`
//!   fallback when an `IN` / row-`IN` set exceeds `QueryMemoryPool`).
//! - Correlated and volatile uncorrelated subqueries are split and executed via [`Apply`] /
//!   [`CorrelatedLeftJoin`] with volatility-guarded memoization.

mod apply;
mod cte;
mod cte_spool;
mod init_plan;
mod lateral;
mod row_in;
mod row_subs;
mod split;
mod table_func;

use rizzdb_core::{DataType, Error, Result, ResultBatch, TableId, Value};
use rizzdb_sql::{BoundFrom, BoundSelect, ExprType, TypedExpr};

use crate::expr::Env;
use crate::select::{self, SelectPlan};
use crate::storage::Storage;

pub(crate) use apply::{Apply, CorrelatedLeftJoin, CorrelatedMultiSub};
pub(crate) use cte::{flatten_derived, for_each_expr_mut, inline_ctes};
pub use cte_spool::CteSpool;
pub(crate) use init_plan::{InitPlanLookup, WithInitPlans, has_init_plan};
pub(crate) use lateral::LateralJoin;
pub(crate) use row_subs::{RowExprMemos, RowExprPlan};
pub(crate) use split::{expr_is_pure_infallible, from_is_pure_infallible};
pub(crate) use table_func::{
    TableFunc, eval_generate_subscripts_values, eval_regexp_matches_values, eval_unnest_values,
    table_func,
};

use apply::{apply_of, apply_shaped, left_join_apply_of, left_join_apply_shaped};
use cte::{arms_derived, for_each_expr, subquery_of};
use cte_spool::eval_ctes;
use init_plan::{lower_uncorrelated_to_init_plans, try_rewrite_uncorrelated_in_to_semi};
use lateral::{has_lateral_join, lateral_join_of, lateral_join_shaped, split_lateral_join};
use split::{correlated_in, has_lazy_uncorrelated, split_correlated};

/// Whether `s` has no `WITH` items, derived tables, `UNION` arms or subqueries: a statement
/// the select planner takes as it is.
pub(crate) fn plain(s: &BoundSelect) -> bool {
    fn no_subquery(e: &TypedExpr) -> bool {
        if subquery_of(e).is_some() {
            return false;
        }
        let mut ok = true;
        e.for_each_child(|c| ok = ok && no_subquery(c));
        ok
    }
    let from_plain = |f: &BoundFrom| !matches!(f, BoundFrom::Subquery { .. });
    let mut ok = s.ctes.is_empty()
        && s.unions.is_empty()
        && s.from.as_ref().is_none_or(from_plain)
        && s.joins.iter().all(|j| !j.lateral && from_plain(&j.right));
    for_each_expr(s, &mut |e| ok = ok && no_subquery(e));
    ok
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Scalar(ExprType),
    Exists(bool),
    In(bool),
    RowIn(bool),
    Array,
}

#[derive(Clone, Debug)]
pub(crate) enum SubVal {
    Value(Value),
    Set(Vec<Value>),
    RowSet(std::sync::Arc<rizzdb_sql::RowInValueSet>),
}

#[derive(Clone, Debug)]
pub(crate) struct Sub {
    pub(crate) kind: Kind,
    pub(crate) plan: Box<Statement>,
    pub(crate) column: DataType,
    pub(crate) row_columns: Vec<DataType>,
}

/// A materialized or recursive CTE planned for execution inside [`Statement::WithCtes`].
#[derive(Clone, Debug)]
pub(crate) enum PlannedCte {
    /// Non-recursive CTE evaluated once into a shared spillable [`CteSpool`].
    Materialized { name: String, query: Statement },
    /// Self-referencing recursive CTE evaluated via semi-naive fixpoint.
    Recursive {
        name: String,
        union_all: bool,
        anchor: Statement,
        step: Statement,
    },
}

/// A planned query: a select plan, a `WITH` CTE DAG, a statement with lazy `InitPlan`s,
/// or a correlated `Apply` / `CorrelatedLeftJoin`.
#[derive(Clone, Debug)]
pub(crate) enum Statement {
    Plan(Box<SelectPlan>),
    WithInitPlans(Box<WithInitPlans>),
    Apply(Box<Apply>),
    CorrelatedLeftJoin(Box<CorrelatedLeftJoin>),
    LateralJoin(Box<LateralJoin>),
    TableFunc(Box<TableFunc>),
    /// Reads a materialized or recursive CTE's [`CteSpool`] from [`Env::cte_tables`].
    CteScan {
        name: String,
    },
    /// Evaluates materialized and/or recursive CTEs into shared [`CteSpool`]s and runs `body`.
    WithCtes {
        ctes: Vec<PlannedCte>,
        body: Box<Statement>,
    },
}

/// Validates grouping rules across `s` and nested subqueries before planning.
pub(crate) fn check_grouping(s: &BoundSelect) -> Result<()> {
    for cte in &s.ctes {
        check_grouping(&cte.query)?;
        if let Some(rec) = &cte.recursive_term {
            check_grouping(rec)?;
        }
    }
    if let Some(BoundFrom::Subquery { query, .. }) = &s.from {
        check_grouping(query)?;
    }
    for j in &s.joins {
        if let BoundFrom::Subquery { query, .. } = &j.right {
            check_grouping(query)?;
        }
    }
    for u in &s.unions {
        check_grouping(&u.select)?;
    }
    let mut err: Option<Error> = None;
    for_each_expr(s, &mut |e| {
        if err.is_none() {
            crate::select::walk(e, |n| {
                if err.is_none()
                    && let Some(sub) = subquery_of(n)
                    && let Err(e) = check_grouping(sub)
                {
                    err = Some(e);
                }
            });
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    Ok(())
}

/// Plans `s` (after [`inline_ctes`]), or `None` when a shape is not covered.
pub(crate) fn plan(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<Statement> {
    debug_assert!(
        if apply_shaped(s) {
            s.verify_invariants_apply().is_ok()
        } else {
            s.verify_invariants().is_ok()
        },
        "subquery::plan received invalid BoundSelect: {:?}",
        if apply_shaped(s) {
            s.verify_invariants_apply()
        } else {
            s.verify_invariants()
        }
    );
    if !s.ctes.is_empty() {
        let mut planned_ctes = Vec::with_capacity(s.ctes.len());
        for cte in &s.ctes {
            if cte.recursive {
                let anchor = plan(&cte.query, &cte.query.output_schema)?;
                let rec = cte.recursive_term.as_ref()?;
                let step = plan(rec, &rec.output_schema)?;
                planned_ctes.push(PlannedCte::Recursive {
                    name: cte.name.clone(),
                    union_all: cte.union_all,
                    anchor,
                    step,
                });
            } else {
                let query = plan(&cte.query, &cte.query.output_schema)?;
                planned_ctes.push(PlannedCte::Materialized {
                    name: cte.name.clone(),
                    query,
                });
            }
        }
        let mut body = s.clone();
        body.ctes.clear();
        let body = plan(&body, columns)?;
        return Some(Statement::WithCtes {
            ctes: planned_ctes,
            body: Box::new(body),
        });
    }
    if plain(s) && !correlated_in(s) && !has_lazy_uncorrelated(s) {
        return select::plan(s, columns).map(|p| Statement::Plan(Box::new(p)));
    }
    if !s.unions.is_empty()
        && (has_lateral_join(s)
            || correlated_in(s)
            || has_lazy_uncorrelated(s)
            || s.unions.iter().any(|u| {
                has_lateral_join(&u.select)
                    || correlated_in(&u.select)
                    || has_lazy_uncorrelated(&u.select)
            }))
    {
        return plan(&arms_derived(s), columns);
    }
    if has_lateral_join(s) {
        if lateral_join_shaped(s) {
            return lateral_join_of(s).map(|j| Statement::LateralJoin(Box::new(j)));
        }
        if let Some((s1, columns1)) = split_lateral_join(s, columns) {
            return plan(&s1, &columns1);
        }
        return None;
    }
    if correlated_in(s) || has_lazy_uncorrelated(s) {
        if apply_shaped(s) {
            return apply_of(s).map(|a| Statement::Apply(Box::new(a)));
        }
        if left_join_apply_shaped(s) {
            return left_join_apply_of(s).map(|j| Statement::CorrelatedLeftJoin(Box::new(j)));
        }
        if let Some((s1, columns1)) = split_correlated(s, columns) {
            return plan(&s1, &columns1);
        }
        return None;
    }
    let mut lowered = s.clone();
    let inits = lower_uncorrelated_to_init_plans(&mut lowered)?;
    if inits.is_empty() {
        return select::plan(s, columns).map(|p| Statement::Plan(Box::new(p)));
    }
    let body = select::plan(&lowered, columns)?;
    let has_soft_in = inits
        .iter()
        .any(|sub| matches!(sub.kind, Kind::In(false) | Kind::RowIn(false)));
    let semi_fallback = if has_soft_in {
        try_rewrite_uncorrelated_in_to_semi(s, columns).map(Box::new)
    } else {
        None
    };
    Some(Statement::WithInitPlans(Box::new(WithInitPlans {
        inits,
        body: Box::new(Statement::Plan(Box::new(body))),
        semi_fallback,
    })))
}

pub(super) enum SubEval<'a> {
    Done(SubVal, rizzdb_core::ctx::Reservation<'a>),
    SpillIn {
        held: rizzdb_core::ctx::Reservation<'a>,
        oom: Option<Error>,
    },
}

impl Sub {
    pub(crate) fn value<'a>(
        &self,
        env: Env<'a>,
        storage: &dyn Storage,
    ) -> Result<(SubVal, rizzdb_core::ctx::Reservation<'a>)> {
        match self.value_inner(env, storage, false)? {
            SubEval::Done(val, held) => Ok((val, held)),
            SubEval::SpillIn { oom, .. } => Err(oom.unwrap_or_else(|| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "unexpected soft IN spill".into(),
            })),
        }
    }

    pub(super) fn value_inner<'a>(
        &self,
        env: Env<'a>,
        storage: &dyn Storage,
        soft_in: bool,
    ) -> Result<SubEval<'a>> {
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        match self.kind {
            Kind::Exists(negated) => {
                let mut found = false;
                self.plan.for_each(env, storage, &mut |b| {
                    if !b.is_empty() {
                        found = true;
                        return Ok(false);
                    }
                    Ok(true)
                })?;
                Ok(SubEval::Done(
                    SubVal::Value(Value::Bool(if negated { !found } else { found })),
                    held,
                ))
            }
            Kind::Scalar(_) => {
                let mut out: Option<Value> = None;
                self.plan.for_each(env, storage, &mut |b| {
                    if b.is_empty() {
                        return Ok(true);
                    }
                    if b.len() > 1 || out.is_some() {
                        return Err(Error::CardinalityViolation {
                            message:
                                "more than one row returned by a subquery used as an expression"
                                    .into(),
                        });
                    }
                    out = Some(b.columns()[0].get(0));
                    Ok(true)
                })?;
                let v = out.unwrap_or(Value::Null);
                let bytes = rizzdb_core::query_memory::value_bytes(&v);
                if bytes > 0 {
                    held.grow(bytes)?;
                }
                Ok(SubEval::Done(SubVal::Value(v), held))
            }
            Kind::In(_) => self.eval_in_set(env, storage, soft_in, held),
            Kind::RowIn(_) => {
                row_in::eval_row_in_set(&self.plan, &self.row_columns, env, storage, soft_in, held)
            }
            Kind::Array => {
                let mut vals = Vec::new();
                self.plan.for_each(env.clone(), storage, &mut |b| {
                    env.rc.check_cancel()?;
                    let col = &b.columns()[0];
                    for r in 0..b.len() {
                        let v = col.get(r);
                        held.grow(rizzdb_core::query_memory::value_bytes(&v) + 16)?;
                        vals.push(v);
                    }
                    Ok(true)
                })?;
                let elem = rizzdb_core::ArrayElemType::from_data_type(self.column)
                    .unwrap_or(rizzdb_core::ArrayElemType::Text);
                let arr = rizzdb_core::ArrayVal::from_1d(elem, &vals)?;
                let val = Value::Array(arr);
                let arr_bytes = rizzdb_core::query_memory::value_bytes(&val);
                let held_now = held.bytes();
                if arr_bytes > held_now {
                    held.grow(arr_bytes - held_now)?;
                } else {
                    held.shrink(held_now - arr_bytes);
                }
                Ok(SubEval::Done(SubVal::Value(val), held))
            }
        }
    }

    fn eval_in_set<'a>(
        &self,
        env: Env<'a>,
        storage: &dyn Storage,
        soft_in: bool,
        mut held: rizzdb_core::ctx::Reservation<'a>,
    ) -> Result<SubEval<'a>> {
        let mut vals = Vec::new();
        let mut seen: rizzdb_core::FoldSet<rizzdb_core::SqlSetKey> =
            rizzdb_core::FoldSet::with_seed(env.rc.hash_seed());
        let mut has_null = false;
        let mut spill_oom: Option<Option<Error>> = None;
        let mut max_batch_bytes = 0usize;
        self.plan.for_each(env.clone(), storage, &mut |b| {
            env.rc.check_cancel()?;
            let b_bytes = rizzdb_core::query_memory::columns_bytes(b.columns(), b.len());
            max_batch_bytes = max_batch_bytes.max(b_bytes);
            let col = &b.columns()[0];
            for r in 0..b.len() {
                let v = col.get(r);
                let delta = if matches!(v, Value::Null) {
                    if has_null {
                        continue;
                    }
                    has_null = true;
                    32
                } else if seen.insert(rizzdb_core::SqlSetKey(v.clone())) {
                    // Charge both `Vec<Value>` storage and downstream `InValueSet` `HashSet` overhead.
                    rizzdb_core::query_memory::value_bytes(&v) + 64
                } else {
                    continue;
                };
                match held.grow(delta) {
                    Ok(()) => {}
                    Err(e @ Error::MemoryBudgetExceeded { .. }) if soft_in => {
                        spill_oom = Some(Some(e));
                        return Ok(false);
                    }
                    Err(e) => return Err(e),
                }
                vals.push(v);
            }
            if soft_in
                && env.rc.remaining_bytes().is_some_and(|rem| {
                    rem < max_batch_bytes
                        .max(env.rc.scan_batch_headroom())
                        .saturating_add(8192)
                })
            {
                spill_oom = Some(None);
                return Ok(false);
            }
            Ok(true)
        })?;
        if let Some(oom) = spill_oom {
            return Ok(SubEval::SpillIn { held, oom });
        }
        Ok(SubEval::Done(SubVal::Set(vals), held))
    }
}

impl Statement {
    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        match self {
            Self::Plan(p) => p.calls(names),
            Self::WithInitPlans(w) => w.calls(names),
            Self::Apply(a) => a.calls(names),
            Self::CorrelatedLeftJoin(j) => j.calls(names),
            Self::LateralJoin(j) => j.calls(names),
            Self::TableFunc(f) => {
                names.iter().any(|n| f.name.eq_ignore_ascii_case(n))
                    || f.args.iter().any(|a| select::calls_expr(a, names))
            }
            Self::CteScan { .. } => false,
            Self::WithCtes { ctes, body } => {
                body.calls(names)
                    || ctes.iter().any(|c| match c {
                        PlannedCte::Materialized { query, .. } => query.calls(names),
                        PlannedCte::Recursive { anchor, step, .. } => {
                            anchor.calls(names) || step.calls(names)
                        }
                    })
            }
        }
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        match self {
            Self::Plan(p) => p.number_scans(next),
            Self::WithInitPlans(w) => w.number_scans(next),
            Self::Apply(a) => a.number_scans(next),
            Self::CorrelatedLeftJoin(j) => j.number_scans(next),
            Self::LateralJoin(j) => j.number_scans(next),
            Self::TableFunc(_) | Self::CteScan { .. } => {}
            Self::WithCtes { ctes, body } => {
                for c in ctes {
                    match c {
                        PlannedCte::Materialized { query, .. } => query.number_scans(next),
                        PlannedCte::Recursive { anchor, step, .. } => {
                            anchor.number_scans(next);
                            step.number_scans(next);
                        }
                    }
                }
                body.number_scans(next);
            }
        }
    }

    pub(crate) fn limit_without_order(&self) -> bool {
        match self {
            Self::Plan(p) => p.limit_without_order(),
            Self::WithInitPlans(w) => w.limit_without_order(),
            Self::Apply(a) => a.limit_without_order(),
            Self::CorrelatedLeftJoin(j) => j.limit_without_order(),
            Self::LateralJoin(j) => j.limit_without_order(),
            Self::TableFunc(_) | Self::CteScan { .. } => false,
            Self::WithCtes { body, .. } => body.limit_without_order(),
        }
    }

    pub(crate) fn tables(&self) -> Box<dyn Iterator<Item = TableId> + '_> {
        match self {
            Self::Plan(p) => p.tables(),
            Self::WithInitPlans(w) => w.tables(),
            Self::Apply(a) => a.tables(),
            Self::CorrelatedLeftJoin(j) => j.tables(),
            Self::LateralJoin(j) => j.tables(),
            Self::TableFunc(_) | Self::CteScan { .. } => Box::new(std::iter::empty()),
            Self::WithCtes { ctes, body } => {
                Box::new(body.tables().chain(ctes.iter().flat_map(|c| match c {
                    PlannedCte::Materialized { query, .. } => query.tables(),
                    PlannedCte::Recursive { anchor, step, .. } => {
                        Box::new(anchor.tables().chain(step.tables()))
                            as Box<dyn Iterator<Item = TableId> + '_>
                    }
                })))
            }
        }
    }

    pub(crate) fn for_each(
        &self,
        env: Env<'_>,
        storage: &dyn Storage,
        emit: &mut dyn FnMut(ResultBatch) -> Result<bool>,
    ) -> Result<()> {
        match self {
            Self::Plan(p) => {
                for b in p.run(env, storage)? {
                    if !emit(b?)? {
                        break;
                    }
                }
                Ok(())
            }
            Self::WithInitPlans(w) => w.for_each(env, storage, emit),
            Self::LateralJoin(j) => j.for_each(env, storage, emit),
            Self::WithCtes { ctes, body } => {
                let (tables, _cte_held) = eval_ctes(ctes, env.clone(), storage)?;
                let body_env = Env {
                    cte_tables: Some(crate::expr::EnvRef::Borrowed(&tables)),
                    ..env
                };
                body.for_each(body_env, storage, emit)
            }
            _ => {
                for b in self.run(env, storage)? {
                    if !emit(b?)? {
                        break;
                    }
                }
                Ok(())
            }
        }
    }

    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        names: Option<&[String]>,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        match self {
            Self::Plan(p) => p.explain(env, storage, names, out),
            Self::WithInitPlans(w) => w.explain(env, storage, names, out),
            Self::Apply(a) => a.explain(env, storage, out),
            Self::CorrelatedLeftJoin(j) => j.explain(env, storage, out),
            Self::LateralJoin(j) => j.explain(env, storage, out),
            Self::TableFunc(f) => {
                out.push(format!("FunctionScan {}", f.name.to_lowercase()));
                Ok(())
            }
            Self::CteScan { name } => {
                out.push(format!("CteScan {name}"));
                Ok(())
            }
            Self::WithCtes { ctes, body } => {
                for c in ctes {
                    match c {
                        PlannedCte::Materialized { name, query } => {
                            out.push(format!("MaterializedCte {name}"));
                            out.nest(|o| query.explain(env, storage, None, o))?;
                        }
                        PlannedCte::Recursive {
                            name,
                            union_all,
                            anchor,
                            step,
                        } => {
                            let mode = if *union_all { "UNION ALL" } else { "UNION" };
                            out.push(format!("RecursiveUnion {name} ({mode})"));
                            out.nest(|o| {
                                anchor.explain(env, storage, None, o)?;
                                step.explain(env, storage, None, o)
                            })?;
                        }
                    }
                }
                body.explain(env, storage, names, out)
            }
        }
    }

    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        match self {
            Self::Plan(p) => p.run(env, storage),
            Self::WithInitPlans(w) => w.run(env, storage),
            Self::Apply(a) => a.run(env, storage),
            Self::CorrelatedLeftJoin(j) => j.run(env, storage),
            Self::LateralJoin(j) => j.run(env, storage),
            Self::TableFunc(f) => f.run(env),
            Self::CteScan { name } => {
                let Some(spool) = env.cte_tables.as_deref().and_then(|m| m.get(name)).cloned()
                else {
                    return Ok(Box::new(std::iter::empty()));
                };
                spool.scan(env.rc)
            }
            Self::WithCtes { ctes, body } => {
                let (tables, cte_held) = eval_ctes(ctes, env.clone(), storage)?;
                let body_env = Env {
                    cte_tables: Some(crate::expr::EnvRef::Shared(std::rc::Rc::new(tables))),
                    ..env
                };
                let inner = body.run(body_env, storage)?;
                Ok(Box::new(HoldIter {
                    inner,
                    _held: cte_held,
                }))
            }
        }
    }
}

struct HoldIter<'a, H> {
    inner: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
    _held: H,
}

impl<H> Iterator for HoldIter<'_, H> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }
}
