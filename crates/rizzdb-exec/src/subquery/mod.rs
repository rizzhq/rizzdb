//! `WITH` CTE DAGs, shared spillable CTE spools, and expression subqueries (`ADR-0079`).
//!
//! - CTEs are lowered by [`cte::inline_ctes`] into a bounded DAG: single-use non-volatile
//!   default CTEs are inlined by move; multi-use, `MATERIALIZED`, volatile, recursive, or
//!   node-cap-exceeding CTEs are evaluated once into a shared spillable [`CteSpool`].
//! - Uncorrelated expression subqueries run once per execution before the outer statement, with
//!   strict RAII [`SpillableBatchIter`] memory reservations.
//! - Correlated subqueries are split and executed via [`Apply`] / [`CorrelatedLeftJoin`] with
//!   volatility-guarded memoization.

mod apply;
mod cte;
mod cte_spool;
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
pub(crate) use lateral::LateralJoin;
pub(crate) use row_subs::{RowExprMemos, RowExprPlan};
pub(crate) use split::{expr_is_pure_infallible, from_is_pure_infallible};
pub(crate) use table_func::{
    TableFunc, eval_generate_subscripts_values, eval_regexp_matches_values, eval_unnest_values,
    table_func,
};

use apply::{apply_of, apply_shaped, left_join_apply_of, left_join_apply_shaped};
use cte::{arms_derived, for_each_expr, subquery_of};
use cte_spool::{CteSpoolBuilder, eval_ctes};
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
pub(crate) enum EmptySkip {
    Never,
    OnEmptyFrom,
    OnEmptyFiltered,
}

fn for_each_uncorrelated_with_scope(
    s: &mut BoundSelect,
    f: &mut dyn FnMut(&mut TypedExpr, EmptySkip) -> Result<()>,
) -> Result<()> {
    let ungrouped_agg = s.group_by.is_empty() && crate::aggregate::aggregates(s);
    if let Some(BoundFrom::TableFunc { args, .. }) = &mut s.from {
        for a in args {
            uncorrelated_in(a, EmptySkip::Never, false, f)?;
        }
    }
    for j in &mut s.joins {
        if let BoundFrom::TableFunc { args, .. } = &mut j.right {
            for a in args {
                uncorrelated_in(a, EmptySkip::Never, false, f)?;
            }
        }
        if let Some(on) = &mut j.on {
            uncorrelated_in(on, EmptySkip::OnEmptyFrom, false, f)?;
        }
    }
    if let Some(fl) = &mut s.filter {
        uncorrelated_in(fl, EmptySkip::OnEmptyFrom, false, f)?;
    }
    for g in &mut s.group_by {
        uncorrelated_in(g, EmptySkip::OnEmptyFiltered, false, f)?;
    }
    let post_filter = if ungrouped_agg {
        EmptySkip::Never
    } else {
        EmptySkip::OnEmptyFiltered
    };
    if let Some(h) = &mut s.having {
        uncorrelated_in(h, post_filter, ungrouped_agg, f)?;
    }
    for p in &mut s.projections {
        uncorrelated_in(&mut p.expr, post_filter, ungrouped_agg, f)?;
    }
    for t in &mut s.distinct_on {
        if let rizzdb_sql::BoundOrderTarget::Expr(e) = t {
            uncorrelated_in(e, post_filter, ungrouped_agg, f)?;
        }
    }
    for o in &mut s.order_by {
        if let rizzdb_sql::BoundOrderTarget::Expr(e) = &mut o.target {
            uncorrelated_in(e, post_filter, ungrouped_agg, f)?;
        }
    }
    if let Some(l) = &mut s.limit_expr {
        uncorrelated_in(l, EmptySkip::Never, false, f)?;
    }
    if let Some(o) = &mut s.offset_expr {
        uncorrelated_in(o, EmptySkip::Never, false, f)?;
    }
    Ok(())
}

fn for_each_uncorrelated(
    s: &mut BoundSelect,
    f: &mut dyn FnMut(&mut TypedExpr) -> Result<()>,
) -> Result<()> {
    for_each_uncorrelated_with_scope(s, &mut |e, _| f(e))
}

fn uncorrelated_in(
    e: &mut TypedExpr,
    empty_skip: EmptySkip,
    skip_inside_agg: bool,
    f: &mut dyn FnMut(&mut TypedExpr, EmptySkip) -> Result<()>,
) -> Result<()> {
    if let TypedExpr::InSubquery { expr, subquery, .. } = e
        && subquery.outer_refs.is_empty()
    {
        uncorrelated_in(expr, empty_skip, skip_inside_agg, f)?;
        return f(e, empty_skip);
    }
    if let TypedExpr::RowInSubquery {
        exprs, subquery, ..
    } = e
        && subquery.outer_refs.is_empty()
    {
        for ex in exprs.iter_mut() {
            uncorrelated_in(ex, empty_skip, skip_inside_agg, f)?;
        }
        return f(e, empty_skip);
    }
    if let Some(sub) = subquery_of(e) {
        if sub.outer_refs.is_empty() {
            return f(e, empty_skip);
        }
        return Ok(());
    }
    let child_skip = if skip_inside_agg
        && match e {
            TypedExpr::Agg { .. } => true,
            TypedExpr::Func { name, .. } => rizzdb_sql::grouping::is_agg_func(name),
            _ => false,
        } {
        EmptySkip::OnEmptyFiltered
    } else {
        empty_skip
    };
    let mut err: Option<Error> = None;
    e.for_each_child_mut(|c| {
        if err.is_none()
            && let Err(e) = uncorrelated_in(c, child_skip, skip_inside_agg, f)
        {
            err = Some(e);
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[derive(Clone, Copy, Debug)]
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
    pub(crate) empty_skip: EmptySkip,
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

/// A planned query: a select plan, a `WITH` CTE DAG, a statement with uncorrelated subqueries,
/// or a correlated `Apply` / `CorrelatedLeftJoin`.
#[derive(Clone, Debug)]
pub(crate) enum Statement {
    Plan(Box<SelectPlan>),
    WithSubqueries {
        select: Box<BoundSelect>,
        columns: Vec<(String, DataType)>,
        subs: Vec<Sub>,
        probe: Box<SelectPlan>,
    },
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
    let mut select = s.clone();
    let mut subs = Vec::new();
    let mut ok = true;
    let _ = for_each_uncorrelated_with_scope(&mut select, &mut |e, empty_skip| {
        match sub_of(e, empty_skip) {
            Some(sub) => subs.push(sub),
            None => ok = false,
        }
        Ok(())
    });
    if !ok {
        return None;
    }
    if subs.is_empty() {
        return select::plan(s, columns).map(|p| Statement::Plan(Box::new(p)));
    }
    let mut dummy_vals: Vec<SubVal> = subs
        .iter()
        .map(|s| match s.kind {
            Kind::In(_) => SubVal::Set(Vec::new()),
            Kind::RowIn(_) => SubVal::RowSet(std::sync::Arc::new(rizzdb_sql::RowInValueSet::new(
                s.row_columns.iter().copied().map(Some).collect(),
            ))),
            _ => SubVal::Value(Value::Null),
        })
        .collect();
    let probe = select::plan(
        &substitute(&select, &subs, &mut dummy_vals, (0, 0)).ok()?,
        columns,
    )?;
    Some(Statement::WithSubqueries {
        select: Box::new(select),
        columns: columns.to_vec(),
        subs,
        probe: Box::new(probe),
    })
}

fn sub_of(e: &TypedExpr, empty_skip: EmptySkip) -> Option<Sub> {
    let (kind, q) = match e {
        TypedExpr::ScalarSubquery { subquery, ty } => (Kind::Scalar(*ty), subquery),
        TypedExpr::Exists { subquery, negated } => (Kind::Exists(*negated), subquery),
        TypedExpr::InSubquery {
            subquery, negated, ..
        } => (Kind::In(*negated), subquery),
        TypedExpr::RowInSubquery {
            subquery, negated, ..
        } => (Kind::RowIn(*negated), subquery),
        TypedExpr::ArraySubquery { subquery, .. } => (Kind::Array, subquery),
        _ => return None,
    };
    let columns: Vec<(String, DataType)> = q
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    let column = columns.first().map_or(DataType::Int64, |c| c.1);
    let row_columns: Vec<DataType> = columns.iter().map(|c| c.1).collect();
    Some(Sub {
        kind,
        plan: Box::new(plan(q, &columns)?),
        column,
        row_columns,
        empty_skip,
    })
}

fn replace_sub_expr(e: &mut TypedExpr, sub: &Sub, val: SubVal, hash_seed: (u64, u64)) {
    let replacement = match (sub.kind, val) {
        (Kind::Scalar(ty), SubVal::Value(v)) => TypedExpr::Literal(v, ty),
        (Kind::Exists(_), SubVal::Value(v)) => {
            TypedExpr::Literal(v, ExprType::Known(DataType::Bool))
        }
        (Kind::Array, SubVal::Value(v)) => {
            let elem = rizzdb_core::ArrayElemType::from_data_type(sub.column)
                .unwrap_or(rizzdb_core::ArrayElemType::Text);
            TypedExpr::Literal(v, ExprType::Known(DataType::Array(elem)))
        }
        (Kind::In(negated), SubVal::Set(set)) => {
            let TypedExpr::InSubquery { expr, .. } = e else {
                unreachable!("Kind::In came from InSubquery");
            };
            let lhs = std::mem::replace(
                expr.as_mut(),
                TypedExpr::Literal(Value::Null, ExprType::Null),
            );
            TypedExpr::in_values_with_seed(lhs, set, sub.column, negated, hash_seed)
        }
        (Kind::RowIn(negated), SubVal::RowSet(values)) => {
            let TypedExpr::RowInSubquery { exprs, .. } = e else {
                unreachable!("Kind::RowIn came from RowInSubquery");
            };
            let lhs = std::mem::take(exprs);
            TypedExpr::RowInSet {
                exprs: lhs,
                values,
                negated,
            }
        }
        (Kind::In(negated), SubVal::Value(_)) => {
            let TypedExpr::InSubquery { expr, .. } = e else {
                unreachable!("Kind::In came from InSubquery");
            };
            let lhs = std::mem::replace(
                expr.as_mut(),
                TypedExpr::Literal(Value::Null, ExprType::Null),
            );
            TypedExpr::in_values_with_seed(lhs, Vec::new(), sub.column, negated, hash_seed)
        }
        (Kind::RowIn(negated), SubVal::Value(_)) => {
            let TypedExpr::RowInSubquery { exprs, .. } = e else {
                unreachable!("Kind::RowIn came from RowInSubquery");
            };
            let lhs = std::mem::take(exprs);
            TypedExpr::RowInSet {
                exprs: lhs,
                values: std::sync::Arc::new(rizzdb_sql::RowInValueSet::new_with_seed(
                    sub.row_columns.iter().copied().map(Some).collect(),
                    hash_seed,
                )),
                negated,
            }
        }
        _ => unreachable!("Sub::kind matched SubVal variant"),
    };
    *e = replacement;
}

fn substitute(
    select: &BoundSelect,
    subs: &[Sub],
    values: &mut [SubVal],
    hash_seed: (u64, u64),
) -> Result<BoundSelect> {
    let mut out = select.clone();
    let mut k = 0;
    for_each_uncorrelated(&mut out, &mut |e| {
        let val = std::mem::replace(&mut values[k], SubVal::Value(Value::Null));
        replace_sub_expr(e, &subs[k], val, hash_seed);
        k += 1;
        Ok(())
    })?;
    Ok(out)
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

    fn value_inner<'a>(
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
            Self::WithSubqueries { subs, probe, .. } => {
                probe.calls(names) || subs.iter().any(|s| s.plan.calls(names))
            }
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
            Self::WithSubqueries { subs, probe, .. } => {
                probe.number_scans(next);
                for s in subs {
                    s.plan.number_scans(next);
                }
            }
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
            Self::WithSubqueries { probe, .. } => probe.limit_without_order(),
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
            Self::WithSubqueries { subs, probe, .. } => Box::new(
                probe
                    .tables()
                    .chain(subs.iter().flat_map(|s| s.plan.tables())),
            ),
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
            Self::LateralJoin(j) => j.for_each(env, storage, emit),
            Self::WithCtes { ctes, body } => {
                let (tables, _cte_held) = eval_ctes(ctes, env.clone(), storage)?;
                let body_env = Env {
                    cte_tables: Some(crate::expr::EnvRef::Borrowed(&tables)),
                    ..env
                };
                body.for_each(body_env, storage, emit)
            }
            Self::WithSubqueries {
                select,
                columns,
                subs,
                ..
            } => {
                let (stmt, _sub_held) =
                    eval_with_subqueries(select, columns, subs, env.clone(), storage)?;
                for_each_with_fresh_scans(stmt, env, storage, emit)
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
            Self::WithSubqueries { subs, probe, .. } => {
                probe.explain(env, storage, names, out)?;
                for (i, sub) in subs.iter().enumerate() {
                    let kind = match sub.kind {
                        Kind::Scalar(_) => "InitPlan Scalar",
                        Kind::Exists(false) => "InitPlan Exists",
                        Kind::Exists(true) => "InitPlan NotExists",
                        Kind::In(false) | Kind::RowIn(false) => "InitPlan In",
                        Kind::In(true) | Kind::RowIn(true) => "InitPlan NotIn",
                        Kind::Array => "InitPlan Array",
                    };
                    out.push(format!("{kind} #{i}"));
                    out.nest(|o| sub.plan.explain(env, storage, None, o))?;
                }
                Ok(())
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
            Self::WithSubqueries {
                select,
                columns,
                subs,
                ..
            } => {
                let (stmt, _sub_held) =
                    eval_with_subqueries(select, columns, subs, env.clone(), storage)?;
                let mut builder = CteSpoolBuilder::new(env.rc, storage);
                for_each_with_fresh_scans(stmt, env.clone(), storage, &mut |b| {
                    env.rc.check_cancel()?;
                    builder.push(&b)?;
                    Ok(true)
                })?;
                Ok(Box::new(builder.finish_iter(env.rc)?))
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

/// Numbers scans on a dynamically planned `Statement` and runs it with matching fresh per-scan
/// filter cells so parameter range pushdown and `TextFilter` cancellation (`ADR-0080`) stay wired.
fn for_each_with_fresh_scans(
    mut stmt: Statement,
    env: Env<'_>,
    storage: &dyn Storage,
    emit: &mut dyn FnMut(ResultBatch) -> Result<bool>,
) -> Result<()> {
    let mut n_scans = 0;
    stmt.number_scans(&mut n_scans);
    let scans = crate::scan_cells(n_scans);
    let fresh_env = Env {
        scans: &scans,
        ..env
    };
    stmt.for_each(fresh_env, storage, emit)
}

fn keep_pure_conjuncts(expr: TypedExpr) -> Option<TypedExpr> {
    let mut parts = Vec::new();
    crate::decorrelate::conjuncts(expr, &mut parts);
    let pure: Vec<TypedExpr> = parts
        .into_iter()
        .filter(|c| !crate::decorrelate::has_subquery(c) && !c.is_volatile())
        .collect();
    rizzdb_sql::combine_typed_conjuncts(pure)
}

/// Returns `true` iff `select`'s `FROM` + `JOIN`s (plus pure and already-evaluated `WHERE`
/// conjuncts when `keep_filter` is true) produce 0 rows.
///
/// Plans the probe directly via [`select::plan`] after ensuring the top-level probe has no
/// remaining subqueries so probing can never recurse back into [`resolve`].
fn probe_is_empty(
    select: &BoundSelect,
    keep_filter: bool,
    subs: &[Sub],
    values: &[SubVal],
    env: Env<'_>,
    storage: &dyn Storage,
) -> Result<bool> {
    if select.from.is_none() {
        return Ok(false);
    }
    let mut probe = select.clone();
    if !values.is_empty() {
        let mut k = 0;
        let _ = for_each_uncorrelated_with_scope(&mut probe, &mut |e, _| {
            if k < values.len() {
                replace_sub_expr(e, &subs[k], values[k].clone(), env.rc.hash_seed());
            }
            k += 1;
            Ok(())
        });
    }
    for j in &mut probe.joins {
        if let Some(on) = j.on.take() {
            j.on = keep_pure_conjuncts(on).or_else(|| {
                (j.kind != rizzdb_sql::JoinKind::Inner).then_some(TypedExpr::Literal(
                    Value::Bool(true),
                    ExprType::Known(DataType::Bool),
                ))
            });
        }
    }
    probe.filter = if keep_filter {
        probe.filter.take().and_then(keep_pure_conjuncts)
    } else {
        None
    };
    probe.group_by.clear();
    probe.having = None;
    probe.order_by.clear();
    probe.distinct = false;
    probe.distinct_on.clear();
    probe.wildcard = false;
    probe.unions.clear();
    probe.limit = Some(1);
    probe.offset = None;
    probe.limit_expr = None;
    probe.offset_expr = None;
    probe.fetch_with_ties = false;
    probe.projections = vec![rizzdb_sql::BoundProjection {
        name: "one".into(),
        expr: TypedExpr::Literal(Value::Int64(1), ExprType::Known(DataType::Int64)),
        data_type: DataType::Int64,
    }];
    probe.output_schema = vec![("one".into(), DataType::Int64)];
    let mut probe_has_top_subquery = false;
    for_each_expr(&probe, &mut |e| {
        probe_has_top_subquery |= crate::decorrelate::has_subquery(e);
    });
    if probe_has_top_subquery {
        return Ok(false);
    }
    let Some(plan) = select::plan(&probe, &probe.output_schema) else {
        return Ok(false);
    };
    let stmt = Statement::Plan(Box::new(plan));
    let mut any = false;
    for_each_with_fresh_scans(stmt, env, storage, &mut |b| {
        if !b.is_empty() {
            any = true;
            return Ok(false);
        }
        Ok(true)
    })?;
    Ok(!any)
}

/// Rewrites top-level uncorrelated `WHERE expr IN (SELECT ...)` conjuncts into spillable
/// `JoinKind::Semi` joins when `InValueSet` / `RowInValueSet` materialization exceeds
/// `QueryMemoryPool`.
fn try_rewrite_uncorrelated_in_to_semi(
    select: &BoundSelect,
    columns: &[(String, DataType)],
) -> Option<Statement> {
    let filter = select.filter.as_ref()?;
    // `JoinKind::Semi` does not append columns to the output slot table, so every rewritten
    // semi-join addresses its right-hand side at the same `rhs_slot`.
    let rhs_slot = crate::decorrelate::slot_types(select)?.len();
    let mut parts = Vec::new();
    crate::decorrelate::conjuncts(filter.clone(), &mut parts);
    let single_conjunct = parts.len() == 1;
    let mut out = select.clone();
    let mut kept = Vec::new();
    let mut prior_infallible = true;
    let mut rewrote = false;
    for (idx, part) in parts.into_iter().enumerate() {
        let mut rewritten_join = None;
        if prior_infallible {
            match &part {
                TypedExpr::InSubquery {
                    expr,
                    subquery,
                    negated: false,
                } if subquery.outer_refs.is_empty()
                    && !subquery.is_volatile()
                    && subquery.locking.is_empty()
                    && subquery.output_schema.len() == 1
                    && !expr.is_volatile()
                    && self::split::select_is_pure_infallible(subquery)
                    && !crate::decorrelate::has_subquery(expr)
                    && !crate::decorrelate::escapes(expr, 0) =>
                {
                    let col_dt = subquery.output_schema[0].1;
                    let rhs_col = TypedExpr::Column(rizzdb_sql::ColumnBinding {
                        scope: rizzdb_sql::ScopeId(0),
                        slot: rizzdb_sql::SlotId(rhs_slot),
                        depth: 0,
                        data_type: col_dt,
                    });
                    let on = rizzdb_sql::TypeCoercer::coerce_expr(TypedExpr::Cmp {
                        op: rizzdb_core::ast::CmpOp::Eq,
                        lhs: expr.clone(),
                        rhs: Box::new(rhs_col),
                    });
                    if single_conjunct || self::split::expr_is_pure_infallible(&on) {
                        rewritten_join = Some(rizzdb_sql::BoundJoin {
                            kind: rizzdb_sql::JoinKind::Semi,
                            natural: false,
                            using: Vec::new(),
                            right: BoundFrom::Subquery {
                                query: subquery.clone(),
                                qualifier: format!("\u{0}insemi{idx}"),
                                columns: subquery.output_schema.clone(),
                            },
                            on: Some(on),
                            lateral: false,
                        });
                    }
                }
                TypedExpr::RowInSubquery {
                    exprs,
                    subquery,
                    negated: false,
                } => {
                    rewritten_join = row_in::rewrite_row_in_to_semi(
                        exprs,
                        subquery,
                        rhs_slot,
                        idx,
                        single_conjunct,
                    );
                }
                _ => {}
            }
        }
        if let Some(join) = rewritten_join {
            out.joins.push(join);
            rewrote = true;
        } else {
            prior_infallible &= self::split::expr_is_pure_infallible(&part);
            kept.push(part);
        }
    }
    if !rewrote {
        return None;
    }
    out.filter = rizzdb_sql::combine_typed_conjuncts(kept);
    plan(&out, columns)
}

fn eval_with_subqueries<'a>(
    select: &BoundSelect,
    columns: &[(String, DataType)],
    subs: &[Sub],
    env: Env<'a>,
    storage: &'a dyn Storage,
) -> Result<(Statement, Vec<rizzdb_core::ctx::Reservation<'a>>)> {
    let mut values = Vec::with_capacity(subs.len());
    let mut sub_held = Vec::with_capacity(subs.len());
    let mut empty_from_cache: Option<bool> = None;
    let mut empty_filtered_cache: Option<bool> = None;
    for sub in subs {
        env.rc.check_cancel()?;
        let soft_in = matches!(sub.kind, Kind::In(false) | Kind::RowIn(false))
            && select.from.is_some()
            && storage.create_spill_file().is_some();
        let eval_res = {
            let _spec = soft_in.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
            sub.value_inner(env.clone(), storage, soft_in)
        };
        match eval_res {
            Ok(SubEval::Done(val, res)) => {
                values.push(val);
                sub_held.push(res);
            }
            Ok(SubEval::SpillIn { held, oom }) => {
                if let Some(semi_stmt) = try_rewrite_uncorrelated_in_to_semi(select, columns) {
                    drop(held);
                    drop(sub_held);
                    return Ok((semi_stmt, Vec::new()));
                }
                if let Some(err) = oom {
                    return Err(err);
                }
                drop(held);
                let (val, res) = sub.value(env.clone(), storage)?;
                values.push(val);
                sub_held.push(res);
            }
            Err(e @ Error::MemoryBudgetExceeded { .. }) if soft_in => {
                if let Some(semi_stmt) = try_rewrite_uncorrelated_in_to_semi(select, columns) {
                    drop(sub_held);
                    return Ok((semi_stmt, Vec::new()));
                }
                return Err(e);
            }
            Err(e)
                if !matches!(
                    e,
                    Error::QueryCancelled { .. } | Error::MemoryBudgetExceeded { .. }
                ) && sub.empty_skip != EmptySkip::Never
                    && select.from.is_some() =>
            {
                let empty = match sub.empty_skip {
                    EmptySkip::OnEmptyFrom => match empty_from_cache {
                        Some(v) => v,
                        None => {
                            let v =
                                probe_is_empty(select, false, subs, &values, env.clone(), storage)?;
                            empty_from_cache = Some(v);
                            v
                        }
                    },
                    EmptySkip::OnEmptyFiltered => match empty_filtered_cache {
                        Some(v) => v,
                        None => {
                            let v =
                                probe_is_empty(select, true, subs, &values, env.clone(), storage)?;
                            empty_filtered_cache = Some(v);
                            v
                        }
                    },
                    EmptySkip::Never => false,
                };
                if empty {
                    values.push(SubVal::Value(Value::Null));
                    sub_held.push(rizzdb_core::ctx::Reservation::new(env.rc));
                } else {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
    let bound = substitute(select, subs, &mut values, env.rc.hash_seed())?;
    let plan = select::plan(&bound, columns).ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: "a statement with its subqueries' values did not plan".into(),
    })?;
    Ok((Statement::Plan(Box::new(plan)), sub_held))
}
