//! `WITH` items and expression subqueries (ADR-0079).
//!
//! - A reference to a `WITH` item becomes the derived table of its statement, so a `WITH` item
//!   is planned where it is read.
//! - A subquery that reads no outer row runs once per execution, before the statement: its
//!   value (a scalar, a truth value, an `IN` set, an array) replaces it, and the statement is
//!   planned with those values, so its access paths see them as constants.

use rizzdb_core::{DataType, Error, Result, ResultBatch, TableId, Value};
use rizzdb_sql::{BoundFrom, BoundOrderTarget, BoundSelect, ExprType, TypedExpr};

use crate::expr::Env;
use crate::select::{self, SelectPlan};
use crate::storage::Storage;

/// `s` with every `WITH` reference, at any depth, replaced by the derived table of its item;
/// `None` when a reference names no item in scope.
pub(crate) fn inline_ctes(s: &BoundSelect) -> Option<BoundSelect> {
    let mut s = s.clone();
    inline(&mut s, &mut Vec::new()).then_some(s)
}

fn inline(s: &mut BoundSelect, scope: &mut Vec<(String, BoundSelect)>) -> bool {
    let depth = scope.len();
    for (name, mut cte) in std::mem::take(&mut s.ctes) {
        if !inline(&mut cte, scope) {
            return false;
        }
        scope.push((name, cte));
    }
    let mut ok = relation(s.from.as_mut(), scope);
    for j in &mut s.joins {
        ok &= relation(Some(&mut j.right), scope);
    }
    for u in &mut s.unions {
        ok &= inline(&mut u.select, scope);
    }
    for_each_expr_mut(s, &mut |e| ok &= inline_expr(e, scope));
    scope.truncate(depth);
    ok
}

fn relation(f: Option<&mut BoundFrom>, scope: &mut Vec<(String, BoundSelect)>) -> bool {
    match f {
        Some(BoundFrom::CteRef {
            cte_name,
            qualifier,
            columns,
        }) => {
            let Some((_, cte)) = scope.iter().rev().find(|(n, _)| n == cte_name) else {
                return false;
            };
            let derived = BoundFrom::Subquery {
                query: Box::new(cte.clone()),
                qualifier: qualifier.clone(),
                columns: columns.clone(),
            };
            *f.expect("matched") = derived;
            true
        }
        Some(BoundFrom::Subquery { query, .. }) => inline(query, scope),
        _ => true,
    }
}

fn inline_expr(e: &mut TypedExpr, scope: &mut Vec<(String, BoundSelect)>) -> bool {
    let mut ok = true;
    if let Some(sub) = subquery_mut(e) {
        ok &= inline(sub, scope);
    }
    e.for_each_child_mut(|c| ok &= inline_expr(c, scope));
    ok
}

/// The statement of an expression subquery.
fn subquery_mut(e: &mut TypedExpr) -> Option<&mut BoundSelect> {
    match e {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery } => Some(subquery),
        _ => None,
    }
}

fn subquery_of(e: &TypedExpr) -> Option<&BoundSelect> {
    match e {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery } => Some(subquery),
        _ => None,
    }
}

/// Calls `f` on each clause expression of `s` (not its `FROM` items' or arms' statements).
pub(crate) fn for_each_expr_mut(s: &mut BoundSelect, f: &mut dyn FnMut(&mut TypedExpr)) {
    for j in &mut s.joins {
        if let Some(on) = &mut j.on {
            f(on);
        }
    }
    if let Some(e) = &mut s.filter {
        f(e);
    }
    for e in &mut s.group_by {
        f(e);
    }
    if let Some(e) = &mut s.having {
        f(e);
    }
    for p in &mut s.projections {
        f(&mut p.expr);
    }
    for o in &mut s.order_by {
        if let BoundOrderTarget::Expr(e) = &mut o.target {
            f(e);
        }
    }
    for e in s.limit_expr.iter_mut().chain(s.offset_expr.iter_mut()) {
        f(e);
    }
}

/// Calls `f` on each subquery of `s` that reads no outer row, outermost first and in one fixed
/// order: its clauses, then its derived tables, then its `UNION` arms.
fn for_each_uncorrelated(
    s: &mut BoundSelect,
    f: &mut dyn FnMut(&mut TypedExpr) -> Result<()>,
) -> Result<()> {
    let mut res = Ok(());
    for_each_expr_mut(s, &mut |e| {
        if res.is_ok() {
            res = uncorrelated_in(e, f);
        }
    });
    res?;
    if let Some(BoundFrom::Subquery { query, .. }) = &mut s.from {
        for_each_uncorrelated(query, f)?;
    }
    for j in &mut s.joins {
        if let BoundFrom::Subquery { query, .. } = &mut j.right {
            for_each_uncorrelated(query, f)?;
        }
    }
    for u in &mut s.unions {
        for_each_uncorrelated(&mut u.select, f)?;
    }
    Ok(())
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
    if subquery_of(e).is_some_and(|s| s.outer_refs.is_empty()) {
        return f(e);
    }
    let mut res = Ok(());
    e.for_each_child_mut(|c| {
        if res.is_ok() {
            res = uncorrelated_in(c, f);
        }
    });
    res
}

/// What a subquery that reads no outer row gives.
#[derive(Clone, Debug)]
enum Kind {
    Scalar(ExprType),
    Exists(bool),
    In(bool),
    Array,
}

/// A subquery run once per execution.
#[derive(Clone, Debug)]
pub(crate) struct Sub {
    kind: Kind,
    plan: Box<Statement>,
    /// The type of its first column.
    column: DataType,
}

/// A planned `SELECT`: directly, or once its subqueries' values are known.
#[derive(Clone, Debug)]
pub(crate) enum Statement {
    Plan(Box<SelectPlan>),
    WithSubqueries {
        /// The statement as bound (its `WITH` items inlined).
        select: Box<BoundSelect>,
        columns: Vec<(String, DataType)>,
        subs: Vec<Sub>,
        /// The plan with each subquery's value `NULL` (or empty), for the plan's properties.
        probe: Box<SelectPlan>,
    },
}

/// Plans `s` (its `WITH` items inlined), or `None` when a shape is not covered.
pub(crate) fn plan(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<Statement> {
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
    let values: Vec<Value> = subs.iter().map(|_| Value::Null).collect();
    let probe = select::plan(&substitute(&select, &subs, &values, &[]).ok()?, columns)?;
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
        TypedExpr::ArraySubquery { subquery } => (Kind::Array, subquery),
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

/// `select` with the `k`-th subquery replaced by its value `values[k]` (an `IN` set's values
/// `sets[k]`).
fn substitute(
    select: &BoundSelect,
    subs: &[Sub],
    values: &[Value],
    sets: &[Vec<Value>],
) -> Result<BoundSelect> {
    let mut s = select.clone();
    let mut k = 0;
    for_each_uncorrelated(&mut s, &mut |e| {
        let sub = &subs[k];
        let v = values[k].clone();
        *e = match (&sub.kind, &*e) {
            (Kind::Scalar(ty), _) => {
                let ty = match ty {
                    ExprType::Known(dt) => ExprType::Known(*dt),
                    _ => ExprType::of_value(&v),
                };
                TypedExpr::Literal(v, ty)
            }
            (Kind::Exists(_), _) => TypedExpr::Literal(v, ExprType::Known(DataType::Bool)),
            (Kind::In(negated), TypedExpr::InSubquery { expr, .. }) => TypedExpr::in_values(
                (**expr).clone(),
                sets.get(k).cloned().unwrap_or_default(),
                sub.column,
                *negated,
            ),
            (Kind::Array, _) => {
                let ty = e.expr_type();
                TypedExpr::Literal(v, ty)
            }
            (Kind::In(_), _) => {
                return Err(Error::InvalidQuery {
                    message: "IN subquery out of place".into(),
                });
            }
        };
        k += 1;
        Ok(())
    })?;
    Ok(s)
}

impl Sub {
    /// The subquery's value, and its rows' values when it is an `IN` set.
    fn value(&self, env: Env<'_>, storage: &dyn Storage) -> Result<(Value, Vec<Value>)> {
        let width = |b: &ResultBatch, what: &str| {
            if b.columns().len() == 1 {
                Ok(())
            } else {
                Err(Error::InvalidQuery {
                    message: format!("{what} must return 1 column, got {}", b.columns().len()),
                })
            }
        };
        match self.kind {
            Kind::Exists(negated) => {
                let mut found = false;
                self.plan.for_each(env, storage, &mut |b| {
                    found |= !b.is_empty();
                    Ok(!found)
                })?;
                Ok((Value::Bool(found ^ negated), Vec::new()))
            }
            Kind::Scalar(_) => {
                let mut out: Option<Value> = None;
                let mut rows = 0usize;
                self.plan.for_each(env, storage, &mut |b| {
                    if b.is_empty() {
                        return Ok(true);
                    }
                    width(&b, "scalar subquery")?;
                    rows += b.len();
                    if rows > 1 {
                        return Err(Error::CardinalityViolation {
                            message: "more than one row returned by a subquery used as an \
                                      expression"
                                .to_owned(),
                        });
                    }
                    out = Some(b.columns()[0].get(0));
                    Ok(true)
                })?;
                Ok((out.unwrap_or(Value::Null), Vec::new()))
            }
            Kind::In(_) | Kind::Array => {
                let mut vals = Vec::new();
                let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
                self.plan.for_each(env, storage, &mut |b| {
                    if b.is_empty() {
                        return Ok(true);
                    }
                    let what = if matches!(self.kind, Kind::In(_)) {
                        "IN subquery"
                    } else {
                        "subquery"
                    };
                    width(&b, what)?;
                    let col = &b.columns()[0];
                    for i in 0..b.len() {
                        let v = col.get(i);
                        held.grow(rizzdb_core::query_memory::value_bytes(&v) + 16)?;
                        vals.push(v);
                    }
                    Ok(true)
                })?;
                if matches!(self.kind, Kind::Array) {
                    let v = crate::funcs::format_pg_array_values(env.rc, &vals)?;
                    return Ok((v, Vec::new()));
                }
                Ok((Value::Null, vals))
            }
        }
    }
}

impl Statement {
    pub(crate) fn reads_clock(&self) -> bool {
        match self {
            Self::Plan(p) => p.reads_clock(),
            Self::WithSubqueries { subs, probe, .. } => {
                probe.reads_clock() || subs.iter().any(|s| s.plan.reads_clock())
            }
        }
    }

    pub(crate) fn limit_without_order(&self) -> bool {
        match self {
            Self::Plan(p) => p.limit_without_order(),
            Self::WithSubqueries { probe, .. } => probe.limit_without_order(),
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
        }
    }

    /// Hands each output batch to `f` until it answers `false`.
    fn for_each(
        &self,
        env: Env<'_>,
        storage: &dyn Storage,
        f: &mut dyn FnMut(ResultBatch) -> Result<bool>,
    ) -> Result<()> {
        match self {
            Self::Plan(p) => {
                for b in p.run(env, storage)? {
                    if !f(b?)? {
                        break;
                    }
                }
                Ok(())
            }
            Self::WithSubqueries { .. } => {
                for b in self.run(env, storage)? {
                    if !f(b?)? {
                        break;
                    }
                }
                Ok(())
            }
        }
    }

    /// The output batches, pulled one at a time.
    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let (select, columns, subs) = match self {
            Self::Plan(p) => return p.run(env, storage),
            Self::WithSubqueries {
                select,
                columns,
                subs,
                ..
            } => (select, columns, subs),
        };
        let mut values = Vec::with_capacity(subs.len());
        let mut sets = Vec::with_capacity(subs.len());
        for sub in subs {
            env.rc.check_cancel()?;
            let (v, set) = sub.value(env, storage)?;
            values.push(v);
            sets.push(set);
        }
        let bound = substitute(select, subs, &values, &sets)?;
        let plan = select::plan(&bound, columns).ok_or_else(|| Error::InvalidQuery {
            message: "a statement with its subqueries' values did not plan".into(),
        })?;
        // The plan lives for this execution only: its output is collected, held against the
        // statement's memory until the caller has taken it.
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        let mut out = Vec::new();
        for b in plan.run(env, storage)? {
            let b = b?;
            held.grow(rizzdb_core::query_memory::columns_bytes(
                b.columns(),
                b.len(),
            ))?;
            out.push(b);
        }
        drop(held);
        Ok(Box::new(out.into_iter().map(Ok)))
    }
}
