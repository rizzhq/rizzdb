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
mod row_subs;
mod split;
mod table_func;

use rizzdb_core::{DataType, Error, Result, ResultBatch, TableId, Value};
use rizzdb_sql::{BoundFrom, BoundSelect, ExprType, TypedExpr};

use crate::expr::Env;
use crate::select::{self, SelectPlan};
use crate::storage::Storage;

pub(crate) use apply::{Apply, CorrelatedLeftJoin};
pub(crate) use cte::{flatten_derived, for_each_expr_mut, inline_ctes};
pub use cte_spool::CteSpool;
pub(crate) use row_subs::{RowExprMemos, RowExprPlan};
pub(crate) use table_func::{TableFunc, table_func};

use apply::{apply_of, apply_shaped, left_join_apply_of, left_join_apply_shaped};
use cte::{arms_derived, for_each_expr, subquery_of};
use cte_spool::{CteSpoolBuilder, eval_ctes};
use split::{correlated_in, split_correlated};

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
        && s.joins.iter().all(|j| from_plain(&j.right));
    for_each_expr(s, &mut |e| ok = ok && no_subquery(e));
    ok
}

fn for_each_uncorrelated(
    s: &mut BoundSelect,
    f: &mut dyn FnMut(&mut TypedExpr) -> Result<()>,
) -> Result<()> {
    let mut err: Option<Error> = None;
    for_each_expr_mut(s, &mut |e| {
        if err.is_none()
            && let Err(e) = uncorrelated_in(e, f)
        {
            err = Some(e);
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn uncorrelated_in(
    e: &mut TypedExpr,
    f: &mut dyn FnMut(&mut TypedExpr) -> Result<()>,
) -> Result<()> {
    if let TypedExpr::InSubquery { expr, subquery, .. } = e
        && subquery.outer_refs.is_empty()
    {
        uncorrelated_in(expr, f)?;
        return f(e);
    }
    if let Some(sub) = subquery_of(e) {
        if sub.outer_refs.is_empty() {
            return f(e);
        }
        return Ok(());
    }
    let mut err: Option<Error> = None;
    e.for_each_child_mut(|c| {
        if err.is_none()
            && let Err(e) = uncorrelated_in(c, f)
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
    Array,
}

#[derive(Clone, Debug)]
pub(crate) struct Sub {
    pub(crate) kind: Kind,
    pub(crate) plan: Box<Statement>,
    pub(crate) column: DataType,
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
    if plain(s) && !correlated_in(s) {
        return select::plan(s, columns).map(|p| Statement::Plan(Box::new(p)));
    }
    if !s.unions.is_empty()
        && (correlated_in(s) || s.unions.iter().any(|u| correlated_in(&u.select)))
    {
        return plan(&arms_derived(s), columns);
    }
    if correlated_in(s) {
        if apply_shaped(s) {
            return apply_of(s).map(|a| Statement::Apply(Box::new(a)));
        }
        if left_join_apply_shaped(s) {
            return left_join_apply_of(s).map(|j| Statement::CorrelatedLeftJoin(Box::new(j)));
        }
        let (s1, columns1) = split_correlated(s, columns)?;
        return plan(&s1, &columns1);
    }
    let mut select = s.clone();
    let mut subs = Vec::new();
    let mut ok = true;
    let _ = for_each_uncorrelated(&mut select, &mut |e| {
        match sub_of(e) {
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
    let mut values: Vec<Value> = subs.iter().map(|_| Value::Null).collect();
    let mut empty_sets: Vec<Vec<Value>> = Vec::new();
    let probe = select::plan(
        &substitute(&select, &subs, &mut values, &mut empty_sets).ok()?,
        columns,
    )?;
    Some(Statement::WithSubqueries {
        select: Box::new(select),
        columns: columns.to_vec(),
        subs,
        probe: Box::new(probe),
    })
}

fn sub_of(e: &TypedExpr) -> Option<Sub> {
    let (kind, q) = match e {
        TypedExpr::ScalarSubquery { subquery, ty } => (Kind::Scalar(*ty), subquery),
        TypedExpr::Exists { subquery, negated } => (Kind::Exists(*negated), subquery),
        TypedExpr::InSubquery {
            subquery, negated, ..
        } => (Kind::In(*negated), subquery),
        TypedExpr::ArraySubquery { subquery, .. } => (Kind::Array, subquery),
        _ => return None,
    };
    let columns: Vec<(String, DataType)> = q
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    let column = columns.first().map_or(DataType::Int64, |c| c.1);
    Some(Sub {
        kind,
        plan: Box::new(plan(q, &columns)?),
        column,
    })
}

fn substitute(
    select: &BoundSelect,
    subs: &[Sub],
    values: &mut [Value],
    sets: &mut [Vec<Value>],
) -> Result<BoundSelect> {
    let mut out = select.clone();
    let mut k = 0;
    for_each_uncorrelated(&mut out, &mut |e| {
        let sub = &subs[k];
        let val = std::mem::replace(&mut values[k], Value::Null);
        let replacement = match sub.kind {
            Kind::Scalar(ty) => TypedExpr::Literal(val, ty),
            Kind::Exists(_) => TypedExpr::Literal(val, ExprType::Known(DataType::Bool)),
            Kind::Array => {
                let elem = rizzdb_core::ArrayElemType::from_data_type(sub.column)
                    .unwrap_or(rizzdb_core::ArrayElemType::Text);
                TypedExpr::Literal(val, ExprType::Known(DataType::Array(elem)))
            }
            Kind::In(negated) => {
                let TypedExpr::InSubquery { expr, .. } = e else {
                    unreachable!("Kind::In came from InSubquery");
                };
                let lhs = std::mem::replace(
                    expr.as_mut(),
                    TypedExpr::Literal(Value::Null, ExprType::Null),
                );
                let set = sets.get_mut(k).map(std::mem::take).unwrap_or_default();
                TypedExpr::in_values(lhs, set, sub.column, negated)
            }
        };
        *e = replacement;
        k += 1;
        Ok(())
    })?;
    Ok(out)
}

impl Sub {
    pub(crate) fn value<'a>(
        &self,
        env: Env<'a>,
        storage: &dyn Storage,
    ) -> Result<(Value, Vec<Value>, rizzdb_core::ctx::Reservation<'a>)> {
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
                Ok((
                    Value::Bool(if negated { !found } else { found }),
                    Vec::new(),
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
                Ok((v, Vec::new(), held))
            }
            Kind::In(_) => {
                let mut vals = Vec::new();
                self.plan.for_each(env, storage, &mut |b| {
                    env.rc.check_cancel()?;
                    let col = &b.columns()[0];
                    for r in 0..b.len() {
                        let v = col.get(r);
                        held.grow(rizzdb_core::query_memory::value_bytes(&v) + 16)?;
                        vals.push(v);
                    }
                    Ok(true)
                })?;
                Ok((Value::Null, vals, held))
            }
            Kind::Array => {
                let mut vals = Vec::new();
                self.plan.for_each(env, storage, &mut |b| {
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
                Ok((val, Vec::new(), held))
            }
        }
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
            Self::TableFunc(f) => {
                names.contains(&f.name.as_str())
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
            Self::WithSubqueries { subs, .. } => {
                for s in subs {
                    s.plan.number_scans(next);
                }
            }
            Self::Apply(a) => a.number_scans(next),
            Self::CorrelatedLeftJoin(j) => j.number_scans(next),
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
            Self::WithCtes { ctes, body } => {
                let (tables, _cte_held) = eval_ctes(ctes, env, storage)?;
                let body_env = Env {
                    cte_tables: Some(&tables),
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
                let mut values = Vec::new();
                let mut sets = Vec::new();
                let mut _sub_held = Vec::new();
                for sub in subs {
                    env.rc.check_cancel()?;
                    let (v, set, res) = sub.value(env, storage)?;
                    values.push(v);
                    sets.push(set);
                    _sub_held.push(res);
                }
                let bound = substitute(select, subs, &mut values, &mut sets)?;
                let plan = select::plan(&bound, columns).ok_or_else(|| Error::InvalidQuery {
                    message: "a statement with its subqueries' values did not plan".into(),
                })?;
                for b in plan.run(env, storage)? {
                    if !emit(b?)? {
                        break;
                    }
                }
                Ok(())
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
                        Kind::In(false) => "InitPlan In",
                        Kind::In(true) => "InitPlan NotIn",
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
            Self::TableFunc(f) => f.run(env),
            Self::CteScan { name } => {
                let Some(spool) = env.cte_tables.and_then(|m| m.get(name)).cloned() else {
                    return Ok(Box::new(std::iter::empty()));
                };
                spool.scan(env.rc)
            }
            Self::WithCtes { ctes, body } => {
                let (tables, _cte_held) = eval_ctes(ctes, env, storage)?;
                let body_env = Env {
                    cte_tables: Some(&tables),
                    ..env
                };
                let mut builder = CteSpoolBuilder::new(env.rc, storage);
                body.for_each(body_env, storage, &mut |b| {
                    env.rc.check_cancel()?;
                    builder.push(&b)?;
                    Ok(true)
                })?;
                Ok(Box::new(builder.finish_iter(env.rc)?))
            }
            Self::WithSubqueries {
                select,
                columns,
                subs,
                ..
            } => {
                let mut values = Vec::new();
                let mut sets = Vec::new();
                let mut _sub_held = Vec::new();
                for sub in subs {
                    env.rc.check_cancel()?;
                    let (v, set, res) = sub.value(env, storage)?;
                    values.push(v);
                    sets.push(set);
                    _sub_held.push(res);
                }
                let bound = substitute(select, subs, &mut values, &mut sets)?;
                let plan = select::plan(&bound, columns).ok_or_else(|| Error::InvalidQuery {
                    message: "a statement with its subqueries' values did not plan".into(),
                })?;
                let mut builder = CteSpoolBuilder::new(env.rc, storage);
                for b in plan.run(env, storage)? {
                    env.rc.check_cancel()?;
                    builder.push(&b?)?;
                }
                Ok(Box::new(builder.finish_iter(env.rc)?))
            }
        }
    }
}
