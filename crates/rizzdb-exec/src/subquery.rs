//! `WITH` items and expression subqueries (ADR-0079).
//!
//! - A reference to a `WITH` item becomes the derived table of its statement, so a `WITH` item
//!   is planned where it is read.
//! - A subquery that reads no outer row runs once per execution, before the statement: its
//!   value (a scalar, a truth value, an `IN` set, an array) replaces it, and the statement is
//!   planned with those values, so its access paths see them as constants.

use std::collections::HashMap;

use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, TableId, Value};
use rizzdb_sql::{
    BoundFrom, BoundOrderTarget, BoundProjection, BoundSelect, ColumnBinding, ExprType, ScopeId,
    SlotId, TypedExpr,
};

use crate::expr::Env;
use crate::select::{self, SelectPlan};
use crate::storage::Storage;

/// `s` with every `WITH` reference, at any depth, replaced by the derived table of its item;
/// `None` when a reference names no item in scope.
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

/// [`for_each_expr_mut`], reading.
fn for_each_expr(s: &BoundSelect, f: &mut dyn FnMut(&TypedExpr)) {
    for j in &s.joins {
        if let Some(on) = &j.on {
            f(on);
        }
    }
    s.filter.iter().for_each(&mut *f);
    s.group_by.iter().for_each(&mut *f);
    s.having.iter().for_each(&mut *f);
    for p in &s.projections {
        f(&p.expr);
    }
    for o in &s.order_by {
        if let BoundOrderTarget::Expr(e) = &o.target {
            f(e);
        }
    }
    s.limit_expr.iter().chain(s.offset_expr.iter()).for_each(f);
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
    /// The rows of `input` with, after its columns, the value of each correlated subquery
    /// for the row.
    Apply(Box<Apply>),
    /// The rows of a table function.
    TableFunc(Box<TableFunc>),
}

/// A table function of the `FROM` list.
#[derive(Clone, Debug)]
pub(crate) struct TableFunc {
    name: String,
    args: Vec<TypedExpr>,
    with_ordinality: bool,
}

/// The most rows `generate_series` gives.
const SERIES_MAX_ROWS: usize = 1_000_000;

/// Rows per output batch of a table function.
const TABLE_FUNC_BATCH: usize = 1024;

/// The table function `f` (a `FROM` item), when the engine runs it.
pub(crate) fn table_func(f: &BoundFrom) -> Option<Statement> {
    let BoundFrom::TableFunc {
        name,
        args,
        columns,
        with_ordinality,
        ..
    } = f
    else {
        return None;
    };
    let ok = match name.as_str() {
        "GENERATE_SERIES" => {
            (2..=3).contains(&args.len()) && columns.first().map(|c| c.1) == Some(DataType::Int64)
        }
        "PG_PARTITION_ANCESTORS" => true,
        _ => false,
    };
    if !ok || !args.iter().all(select::covered) || args.iter().any(reads_row) {
        return None;
    }
    Some(Statement::TableFunc(Box::new(TableFunc {
        name: name.clone(),
        args: args.clone(),
        with_ordinality: *with_ordinality,
    })))
}

fn reads_row(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| found |= matches!(n, TypedExpr::Column(_)));
    found
}

impl TableFunc {
    fn run<'a>(&self, env: Env<'a>) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut values = Vec::with_capacity(self.args.len());
        for a in &self.args {
            values.push(crate::expr::eval_row(a, &[], &[], &env)?);
        }
        if self.name != "GENERATE_SERIES" {
            return Ok(Box::new(std::iter::empty()));
        }
        let step = values.get(2).cloned().unwrap_or(Value::Int64(1));
        let (Value::Int64(start), Value::Int64(stop), Value::Int64(step)) =
            (values[0].clone(), values[1].clone(), step)
        else {
            return Ok(Box::new(std::iter::empty()));
        };
        if step == 0 {
            return Err(Error::InvalidQuery {
                message: "step size cannot equal zero in generate_series".into(),
            });
        }
        let with_ordinality = self.with_ordinality;
        let mut next = Some(start);
        let mut rows = 0usize;
        Ok(Box::new(std::iter::from_fn(move || {
            let mut cur = next?;
            if !((step > 0 && cur <= stop) || (step < 0 && cur >= stop)) {
                return None;
            }
            if let Err(e) = env.rc.check_cancel() {
                next = None;
                return Some(Err(e));
            }
            let mut col = Column::with_capacity(DataType::Int64, TABLE_FUNC_BATCH);
            let mut ord = Column::with_capacity(DataType::Int64, TABLE_FUNC_BATCH);
            while col.len() < TABLE_FUNC_BATCH
                && ((step > 0 && cur <= stop) || (step < 0 && cur >= stop))
            {
                if rows >= SERIES_MAX_ROWS {
                    next = None;
                    return Some(Err(Error::InvalidQuery {
                        message: "generate_series exceeded row limit".into(),
                    }));
                }
                rows += 1;
                col.push_i64(cur);
                if with_ordinality {
                    ord.push_i64(rows as i64);
                }
                match cur.checked_add(step) {
                    Some(n) => cur = n,
                    None => {
                        next = None;
                        let mut cols = vec![col];
                        if with_ordinality {
                            cols.push(ord);
                        }
                        return Some(Ok(ResultBatch::new(cols)));
                    }
                }
            }
            next = Some(cur);
            let mut cols = vec![col];
            if with_ordinality {
                cols.push(ord);
            }
            Some(Ok(ResultBatch::new(cols)))
        })))
    }
}

/// Subqueries that read outer columns, run once per distinct outer value: their outer columns
/// are parameters after the statement's own.
#[derive(Clone, Debug)]
pub(crate) struct Apply {
    input: SelectPlan,
    subs: Vec<Correlated>,
}

#[derive(Clone, Debug)]
struct Correlated {
    sub: Sub,
    /// The input columns it reads, in parameter order.
    outer: Vec<usize>,
    /// The statement's own parameters before them.
    own_params: usize,
}

/// Plans `s` (its `WITH` items inlined), or `None` when a shape is not covered.
pub(crate) fn plan(s: &BoundSelect, columns: &[(String, DataType)]) -> Option<Statement> {
    if plain(s) && !correlated_in(s) {
        return select::plan(s, columns).map(|p| Statement::Plan(Box::new(p)));
    }
    if correlated_in(s) {
        if apply_shaped(s) {
            return apply_of(s).map(|a| Statement::Apply(Box::new(a)));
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
    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        match self {
            Self::Plan(p) => p.calls(names),
            Self::WithSubqueries { subs, probe, .. } => {
                probe.calls(names) || subs.iter().any(|s| s.plan.calls(names))
            }
            Self::Apply(a) => {
                a.input.calls(names) || a.subs.iter().any(|c| c.sub.plan.calls(names))
            }
            Self::TableFunc(f) => f.args.iter().any(|e| crate::select::calls_expr(e, names)),
        }
    }

    pub(crate) fn limit_without_order(&self) -> bool {
        match self {
            Self::Plan(p) => p.limit_without_order(),
            Self::WithSubqueries { probe, .. } => probe.limit_without_order(),
            Self::Apply(a) => a.input.limit_without_order(),
            Self::TableFunc(_) => false,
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
            Self::Apply(a) => Box::new(
                a.input
                    .tables()
                    .chain(a.subs.iter().flat_map(|c| c.sub.plan.tables())),
            ),
            Self::TableFunc(_) => Box::new(std::iter::empty()),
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
            Self::WithSubqueries { .. } | Self::Apply(_) | Self::TableFunc(_) => {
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
            Self::Apply(a) => return a.run(env, storage),
            Self::TableFunc(f) => return f.run(env),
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

/// Whether a clause of `s` holds a subquery that reads `s`'s row.
fn correlated_in(s: &BoundSelect) -> bool {
    let mut found = false;
    for_each_expr(s, &mut |e| found |= has_correlated(e));
    found
}

fn has_correlated(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| found |= is_correlated(n));
    found
}

fn is_correlated(e: &TypedExpr) -> bool {
    subquery_of(e).is_some_and(|q| !q.outer_refs.is_empty())
}

/// `s` as the derived table of its `FROM` columns through its `WHERE` conjuncts without a
/// correlated subquery, followed by a column per correlated subquery, read by `s`'s clauses in
/// their place.
fn split_correlated(
    s: &BoundSelect,
    columns: &[(String, DataType)],
) -> Option<(BoundSelect, Vec<(String, DataType)>)> {
    if !s.unions.is_empty()
        || s.group_by.iter().any(has_correlated)
        || s.limit_expr
            .iter()
            .chain(s.offset_expr.iter())
            .any(has_correlated)
        || s.joins
            .iter()
            .any(|j| j.on.as_ref().is_some_and(has_correlated))
    {
        return None;
    }
    let types = crate::decorrelate::slot_types(s)?;
    let width = types.len();
    let aggregates = crate::aggregate::aggregates(s);
    let mut s1 = s.clone();
    let mut pulled: Vec<(TypedExpr, DataType)> = Vec::new();
    let mut ok = true;
    let mut pull = |e: &mut TypedExpr, ok: &mut bool| pull_correlated(e, width, &mut pulled, ok);
    let mut inner = Vec::new();
    let mut outer = Vec::new();
    if let Some(f) = s1.filter.take() {
        let mut parts = Vec::new();
        crate::decorrelate::conjuncts(f, &mut parts);
        for mut c in parts {
            if has_correlated(&c) {
                pull(&mut c, &mut ok);
                outer.push(c);
            } else {
                inner.push(c);
            }
        }
    }
    s1.filter = rizzdb_sql::combine_typed_conjuncts(outer);
    let in_select = s1.projections.iter().any(|p| has_correlated(&p.expr))
        || s1.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => has_correlated(e),
            BoundOrderTarget::OutputSlot(_) => false,
        });
    let in_having = s.having.as_ref().is_some_and(has_correlated);
    if (in_select || in_having) && aggregates {
        return if s.filter.as_ref().is_some_and(has_correlated) {
            None
        } else {
            split_aggregate(s, columns)
        };
    }
    for p in &mut s1.projections {
        pull(&mut p.expr, &mut ok);
    }
    for o in &mut s1.order_by {
        if let BoundOrderTarget::Expr(e) = &mut o.target {
            pull(e, &mut ok);
        }
    }
    if !ok || pulled.is_empty() {
        return None;
    }
    let mut projections: Vec<BoundProjection> = types
        .iter()
        .enumerate()
        .map(|(i, &data_type)| BoundProjection {
            name: format!("c{i}"),
            expr: TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(i),
                depth: 0,
                data_type,
            }),
            data_type,
        })
        .collect();
    for (e, data_type) in pulled {
        projections.push(BoundProjection {
            name: format!("c{}", projections.len()),
            expr: e,
            data_type,
        });
    }
    let derived_columns: Vec<(String, DataType)> = projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    let mut s0 = s.clone();
    s0.filter = rizzdb_sql::combine_typed_conjuncts(inner);
    s0.group_by.clear();
    s0.having = None;
    s0.projections = projections;
    s0.order_by.clear();
    s0.limit = None;
    s0.offset = None;
    s0.limit_expr = None;
    s0.offset_expr = None;
    s0.distinct = false;
    s0.wildcard = false;
    s0.output_schema = derived_columns.clone();
    s1.from = Some(BoundFrom::Subquery {
        query: Box::new(s0),
        qualifier: "\u{0}apply".into(),
        columns: derived_columns,
    });
    s1.joins.clear();
    Some((s1, columns.to_vec()))
}

/// `s`, which aggregates, as its aggregation (a derived table of its other outputs and the
/// grouped columns its correlated subqueries read) followed by the subqueries over its rows.
/// Each correlated subquery is a whole select-list or `ORDER BY` item.
fn split_aggregate(
    s: &BoundSelect,
    columns: &[(String, DataType)],
) -> Option<(BoundSelect, Vec<(String, DataType)>)> {
    let mut agg = s.clone();
    agg.projections = Vec::new();
    agg.order_by = Vec::new();
    agg.limit = None;
    agg.offset = None;
    agg.limit_expr = None;
    agg.offset_expr = None;
    agg.distinct = false;
    agg.wildcard = false;
    let column = |slot: usize, data_type: DataType| {
        TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(slot),
            depth: 0,
            data_type,
        })
    };
    // The aggregation's output that carries `e`.
    let carry = |agg: &mut BoundSelect, e: TypedExpr, data_type: DataType| -> TypedExpr {
        let at = agg.projections.len();
        agg.projections.push(BoundProjection {
            name: format!("c{at}"),
            expr: e,
            data_type,
        });
        column(at, data_type)
    };
    let mut carried: Vec<(usize, usize)> = Vec::new();
    // `e` with its reads of the statement's grouped columns read from the aggregation.
    let mut rebind = |agg: &mut BoundSelect, e: &TypedExpr| -> Option<TypedExpr> {
        let mut e = e.clone();
        let body = subquery_mut(&mut e)?;
        let mut reads = Vec::new();
        visit_at(body, 0, &mut |q, n| {
            for_each_expr_mut(q, &mut |x| {
                crate::select::walk(x, |c| {
                    if let TypedExpr::Column(b) = c
                        && b.depth == n + 1
                    {
                        reads.push((b.slot.0, b.data_type));
                    }
                });
            });
        });
        for (slot, data_type) in reads {
            if carried.iter().any(|&(s, _)| s == slot) {
                continue;
            }
            let grouped = s
                .group_by
                .iter()
                .any(|g| matches!(g, TypedExpr::Column(b) if b.depth == 0 && b.slot.0 == slot));
            if !grouped {
                return None;
            }
            let at = agg.projections.len();
            carry(agg, column(slot, data_type), data_type);
            carried.push((slot, at));
        }
        visit_at(body, 0, &mut |q, n| {
            for_each_expr_mut(q, &mut |x| move_slots(x, n + 1, &carried));
            q.outer_refs.iter_mut().for_each(|b| {
                if b.depth == n + 1
                    && let Some(&(_, at)) = carried.iter().find(|&&(s, _)| s == b.slot.0)
                {
                    b.slot = SlotId(at);
                }
            });
        });
        Some(e)
    };
    // `HAVING` conjuncts with a correlated subquery filter the aggregation's rows when the
    // subqueries are all they read.
    let mut having = Vec::new();
    let mut after = Vec::new();
    if let Some(h) = agg.having.take() {
        let mut parts = Vec::new();
        crate::decorrelate::conjuncts(h, &mut parts);
        for c in parts {
            if !has_correlated(&c) {
                having.push(c);
                continue;
            }
            let mut c = c;
            let mut ok = true;
            rebind_in(&mut c, &mut |e| rebind(&mut agg, e), &mut ok);
            if !ok {
                return None;
            }
            after.push(c);
        }
    }
    agg.having = rizzdb_sql::combine_typed_conjuncts(having);
    let mut projections = Vec::with_capacity(s.projections.len());
    for p in &s.projections {
        let expr = if is_correlated(&p.expr) {
            rebind(&mut agg, &p.expr)?
        } else if has_correlated(&p.expr) {
            return None;
        } else {
            carry(&mut agg, p.expr.clone(), p.data_type)
        };
        projections.push(BoundProjection {
            name: p.name.clone(),
            expr,
            data_type: p.data_type,
        });
    }
    let mut order_by = Vec::with_capacity(s.order_by.len());
    for o in &s.order_by {
        let target = match &o.target {
            BoundOrderTarget::OutputSlot(k) => BoundOrderTarget::OutputSlot(*k),
            BoundOrderTarget::Expr(e) if is_correlated(e) => {
                BoundOrderTarget::Expr(rebind(&mut agg, e)?)
            }
            BoundOrderTarget::Expr(e) if has_correlated(e) => return None,
            BoundOrderTarget::Expr(e) => {
                let data_type = e.data_type().unwrap_or(DataType::Int64);
                BoundOrderTarget::Expr(carry(&mut agg, e.clone(), data_type))
            }
        };
        order_by.push(rizzdb_sql::BoundOrderItem {
            target,
            order: o.order,
        });
    }
    let derived_columns: Vec<(String, DataType)> = agg
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    agg.output_schema = derived_columns.clone();
    let mut s2 = s.clone();
    s2.from = Some(BoundFrom::Subquery {
        query: Box::new(agg),
        qualifier: "\u{0}group".into(),
        columns: derived_columns,
    });
    s2.joins.clear();
    s2.filter = rizzdb_sql::combine_typed_conjuncts(after);
    s2.group_by.clear();
    s2.having = None;
    s2.projections = projections;
    s2.order_by = order_by;
    Some((s2, columns.to_vec()))
}

/// `e` with each correlated subquery replaced by `f`'s; clears `ok` when `e` reads a column or
/// aggregates outside them, or `f` fails.
fn rebind_in(e: &mut TypedExpr, f: &mut dyn FnMut(&TypedExpr) -> Option<TypedExpr>, ok: &mut bool) {
    if is_correlated(e) {
        match f(e) {
            Some(r) => *e = r,
            None => *ok = false,
        }
        return;
    }
    match e {
        TypedExpr::Column(_) | TypedExpr::Agg { .. } => *ok = false,
        TypedExpr::Func { name, .. } if rizzdb_sql::grouping::is_agg_func(name) => *ok = false,
        _ => {}
    }
    if subquery_of(e).is_some() {
        *ok = false;
        return;
    }
    e.for_each_child_mut(|c| rebind_in(c, f, ok));
}

/// `e` with each read at `depth` of a carried slot read from its aggregation column.
fn move_slots(e: &mut TypedExpr, depth: u16, carried: &[(usize, usize)]) {
    if let TypedExpr::Column(b) = e
        && b.depth == depth
        && let Some(&(_, at)) = carried.iter().find(|&&(s, _)| s == b.slot.0)
    {
        b.slot = SlotId(at);
    }
    e.for_each_child_mut(|c| move_slots(c, depth, carried));
}

/// Replaces each correlated subquery in `e` by a read of the column after the `FROM` columns
/// and the ones pulled before it.
fn pull_correlated(
    e: &mut TypedExpr,
    width: usize,
    pulled: &mut Vec<(TypedExpr, DataType)>,
    ok: &mut bool,
) {
    if matches!(
        e,
        TypedExpr::Case { .. } | TypedExpr::And(..) | TypedExpr::Or(..)
    ) && has_correlated(e)
    {
        // Evaluated only where a branch is taken, which a column computed for each row
        // does not keep.
        *ok = false;
        return;
    }
    if is_correlated(e) {
        let Some(data_type) = correlated_type(e) else {
            *ok = false;
            return;
        };
        let slot = width + pulled.len();
        let column = TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(slot),
            depth: 0,
            data_type,
        });
        pulled.push((std::mem::replace(e, column), data_type));
        return;
    }
    e.for_each_child_mut(|c| pull_correlated(c, width, pulled, ok));
}

/// The type of a correlated subquery's value; `None` for one the apply does not run.
fn correlated_type(e: &TypedExpr) -> Option<DataType> {
    match e {
        TypedExpr::Exists { .. } => Some(DataType::Bool),
        TypedExpr::ArraySubquery { .. } => Some(DataType::Text),
        TypedExpr::ScalarSubquery { subquery, ty } => match ty {
            ExprType::Known(dt) => Some(*dt),
            _ => subquery.projections.first().map(|p| p.data_type),
        },
        _ => None,
    }
}

/// Whether `s` is its `FROM` columns followed by correlated subqueries and nothing else.
fn apply_shaped(s: &BoundSelect) -> bool {
    if s.filter.as_ref().is_some_and(has_correlated)
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
        || s.distinct
        || !s.unions.is_empty()
    {
        return false;
    }
    let Some(width) = crate::decorrelate::slot_types(s).map(|t| t.len()) else {
        return false;
    };
    s.projections.len() > width
        && s.projections
            .iter()
            .enumerate()
            .all(|(i, p)| match &p.expr {
                TypedExpr::Column(b) => i < width && b.depth == 0 && b.slot.0 == i,
                e => i >= width && is_correlated(e),
            })
}

/// `s` as an apply when it is its `FROM` columns followed by correlated subqueries and nothing
/// else.
fn apply_of(s: &BoundSelect) -> Option<Apply> {
    if s.filter.as_ref().is_some_and(has_correlated)
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.limit_expr.is_some()
        || s.offset_expr.is_some()
        || s.distinct
        || !s.unions.is_empty()
    {
        return None;
    }
    let types = crate::decorrelate::slot_types(s)?;
    let width = types.len();
    if s.projections.len() <= width {
        return None;
    }
    for (i, p) in s.projections[..width].iter().enumerate() {
        match &p.expr {
            TypedExpr::Column(b) if b.depth == 0 && b.slot.0 == i => {}
            _ => return None,
        }
    }
    let mut subs = Vec::new();
    for p in &s.projections[width..] {
        if !is_correlated(&p.expr) {
            return None;
        }
        subs.push(correlated_of(&p.expr)?);
    }
    let mut base = s.clone();
    base.projections.truncate(width);
    base.output_schema.truncate(width);
    let columns: Vec<(String, DataType)> = base
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    Some(Apply {
        input: select::plan(&base, &columns)?,
        subs,
    })
}

fn correlated_of(e: &TypedExpr) -> Option<Correlated> {
    let column = correlated_type(e)?;
    let mut e = e.clone();
    let body = subquery_mut(&mut e)?;
    if outer_aggregate(body) {
        return None;
    }
    let own_params = max_param(body);
    let mut outer = Vec::new();
    let mut ok = true;
    bind_outer(body, 0, own_params, &mut outer, &mut ok);
    if !ok {
        return None;
    }
    let kind = match &e {
        TypedExpr::ScalarSubquery { .. } => Kind::Scalar(ExprType::Known(column)),
        TypedExpr::Exists { negated, .. } => Kind::Exists(*negated),
        TypedExpr::ArraySubquery { .. } => Kind::Array,
        _ => return None,
    };
    let body = subquery_of(&e)?;
    let body_columns: Vec<(String, DataType)> = body
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    let sub_column = body_columns.first().map_or(DataType::Int64, |c| c.1);
    Some(Correlated {
        sub: Sub {
            kind,
            plan: Box::new(plan(body, &body_columns)?),
            column: sub_column,
        },
        outer,
        own_params,
    })
}

/// Whether an aggregate of `s` reads an outer column: it aggregates the outer statement's rows.
fn outer_aggregate(s: &BoundSelect) -> bool {
    let mut s = s.clone();
    let mut found = false;
    for_each_expr_mut(&mut s, &mut |e| {
        crate::select::walk(e, |n| {
            let agg = match n {
                TypedExpr::Agg { .. } => true,
                TypedExpr::Func { name, .. } => rizzdb_sql::grouping::is_agg_func(name),
                _ => false,
            };
            if agg {
                crate::select::walk(n, |c| {
                    found |= matches!(c, TypedExpr::Column(b) if b.depth > 0);
                });
            }
        });
    });
    found
}

/// The largest parameter index `s` reads, at any depth.
fn max_param(s: &BoundSelect) -> usize {
    let mut s = s.clone();
    let mut max = 0;
    visit_selects(&mut s, &mut |q, _| {
        for_each_expr_mut(q, &mut |e| {
            crate::select::walk(e, |n| {
                if let TypedExpr::Param { index, .. } = n {
                    max = max.max(*index);
                }
            });
        });
    });
    max
}

/// Calls `f` on `s` and every statement nested in it, with its nesting below `s`.
fn visit_selects(s: &mut BoundSelect, f: &mut dyn FnMut(&mut BoundSelect, u16)) {
    visit_at(s, 0, f);
}

fn visit_at(s: &mut BoundSelect, n: u16, f: &mut dyn FnMut(&mut BoundSelect, u16)) {
    f(s, n);
    // A derived table sees no peer `FROM` item: its outer rows start one level further out.
    // A `UNION` arm reads them at the statement's depth.
    if let Some(BoundFrom::Subquery { query, .. }) = &mut s.from {
        visit_at(query, n + 1, f);
    }
    for j in &mut s.joins {
        if let BoundFrom::Subquery { query, .. } = &mut j.right {
            visit_at(query, n + 1, f);
        }
    }
    for u in &mut s.unions {
        visit_at(&mut u.select, n, f);
    }
    for_each_expr_mut(s, &mut |e| nested_selects(e, n + 1, f));
}

fn nested_selects(e: &mut TypedExpr, n: u16, f: &mut dyn FnMut(&mut BoundSelect, u16)) {
    if let Some(q) = subquery_mut(e) {
        visit_at(q, n, f);
    }
    e.for_each_child_mut(|c| nested_selects(c, n, f));
}

/// Replaces each read of the applying statement's row in `s` (nesting `n` below the
/// subquery) by a parameter after `own`; `outer` collects the slots read. Clears `ok` on a read
/// further out.
fn bind_outer(s: &mut BoundSelect, n: u16, own: usize, outer: &mut Vec<usize>, ok: &mut bool) {
    visit_at(s, n, &mut |q, n| {
        for_each_expr_mut(q, &mut |e| bind_expr(e, n, own, outer, ok));
        if let Some(BoundFrom::TableFunc { args, .. }) = &mut q.from {
            for a in args {
                bind_expr(a, n, own, outer, ok);
            }
        }
        q.outer_refs.retain(|b| b.depth != n + 1);
        if q.outer_refs.iter().any(|b| b.depth > n + 1) {
            *ok = false;
        }
    });
}

fn bind_expr(e: &mut TypedExpr, n: u16, own: usize, outer: &mut Vec<usize>, ok: &mut bool) {
    if let TypedExpr::Column(b) = e {
        if b.depth == n + 1 {
            let slot = b.slot.0;
            let k = match outer.iter().position(|&s| s == slot) {
                Some(k) => k,
                None => {
                    outer.push(slot);
                    outer.len() - 1
                }
            };
            *e = TypedExpr::Param {
                index: own + k + 1,
                ty: ExprType::Known(b.data_type),
            };
        } else if b.depth > n + 1 {
            *ok = false;
        }
        return;
    }
    // Subquery bodies are visited as statements of their own.
    e.for_each_child_mut(|c| bind_expr(c, n, own, outer, ok));
}

impl Apply {
    fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let input = self.input.run(env, storage)?;
        let mut memo: Vec<HashMap<Vec<Value>, Value>> = vec![HashMap::new(); self.subs.len()];
        let mut held = rizzdb_core::ctx::Reservation::new(env.rc);
        Ok(Box::new(input.map(move |b| {
            let b = b?;
            let n = b.len();
            let mut cols = b.into_columns();
            let mut added = Vec::with_capacity(self.subs.len());
            for (c, memo) in self.subs.iter().zip(memo.iter_mut()) {
                let mut out = Column::with_capacity(c.sub_type(), n);
                for i in 0..n {
                    let key: Vec<Value> = c.outer.iter().map(|&s| cols[s].get(i)).collect();
                    let v = match memo.get(&key) {
                        Some(v) => v.clone(),
                        None => {
                            env.rc.check_cancel()?;
                            let mut params: Vec<Value> = env.params.to_vec();
                            params.resize(c.own_params, Value::Null);
                            params.extend(key.iter().cloned());
                            let inner = Env {
                                params: &params,
                                ..env
                            };
                            let (v, _) = c.sub.value(inner, storage)?;
                            let bytes: usize = key
                                .iter()
                                .chain(std::iter::once(&v))
                                .map(rizzdb_core::query_memory::value_bytes)
                                .sum();
                            held.grow(bytes + 64)?;
                            memo.insert(key, v.clone());
                            v
                        }
                    };
                    out.try_push(&v)
                        .map_err(|message| Error::InvalidQuery { message })?;
                }
                added.push(out);
            }
            cols.extend(added);
            Ok(ResultBatch::new(cols))
        })))
    }
}

impl Correlated {
    fn sub_type(&self) -> DataType {
        match self.sub.kind {
            Kind::Exists(_) => DataType::Bool,
            Kind::Array => DataType::Text,
            Kind::Scalar(ExprType::Known(dt)) => dt,
            _ => self.sub.column,
        }
    }
}
