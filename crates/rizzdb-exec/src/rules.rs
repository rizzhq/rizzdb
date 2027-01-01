//! Statement rules both engines raise before running a statement.

use rizzdb_core::{Error, Result};
use rizzdb_sql::{BoundOrderTarget, BoundSelect, TypedExpr};

fn statement_exprs(b: &BoundSelect) -> impl Iterator<Item = &TypedExpr> {
    b.filter
        .iter()
        .chain(&b.group_by)
        .chain(&b.having)
        .chain(b.projections.iter().map(|p| &p.expr))
        .chain(b.distinct_on.iter().filter_map(|t| match t {
            BoundOrderTarget::Expr(e) => Some(e),
            BoundOrderTarget::OutputSlot(_) => None,
        }))
        .chain(b.order_by.iter().filter_map(|o| match &o.target {
            BoundOrderTarget::Expr(e) => Some(e),
            BoundOrderTarget::OutputSlot(_) => None,
        }))
}

fn subquery_of(e: &TypedExpr) -> Option<&BoundSelect> {
    match e {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::RowInSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => Some(subquery),
        _ => None,
    }
}

/// Rejects an aggregate in a subquery whose argument reads outer columns only: it would
/// aggregate over the outer query, which is not supported.
///
/// # Errors
///
/// `Unsupported` for the first such aggregate.
pub fn check_outer_aggregates(b: &BoundSelect) -> Result<()> {
    fn reads(e: &TypedExpr, local: &mut bool, outer: &mut bool) {
        match e {
            TypedExpr::Column(c) if c.depth == 0 => *local = true,
            TypedExpr::Column(_) => *outer = true,
            TypedExpr::InSubquery { expr, .. } => reads(expr, local, outer),
            TypedExpr::RowInSubquery { exprs, .. } => {
                for ex in exprs {
                    reads(ex, local, outer);
                }
            }
            _ if subquery_of(e).is_some() => {}
            _ => e.for_each_child(|c| reads(c, local, outer)),
        }
    }
    fn walk_expr(e: &TypedExpr, in_sub: bool) -> Result<()> {
        if let Some(sub) = subquery_of(e) {
            match e {
                TypedExpr::InSubquery { expr, .. } => walk_expr(expr, in_sub)?,
                TypedExpr::RowInSubquery { exprs, .. } => {
                    for ex in exprs {
                        walk_expr(ex, in_sub)?;
                    }
                }
                _ => {}
            }
            return walk_select(sub, true);
        }
        let is_agg = matches!(e, TypedExpr::Agg { .. })
            || matches!(e, TypedExpr::Func { name, .. } if rizzdb_sql::grouping::is_agg_func(name));
        if in_sub && is_agg {
            let (mut local, mut outer) = (false, false);
            e.for_each_child(|c| reads(c, &mut local, &mut outer));
            if outer && !local {
                return Err(Error::Unsupported {
                    message: "aggregate function over outer query columns in correlated \
                              subquery is not supported"
                        .to_owned(),
                });
            }
        }
        let mut res = Ok(());
        e.for_each_child(|c| {
            if res.is_ok() {
                res = walk_expr(c, in_sub);
            }
        });
        res
    }
    fn walk_from(from: &rizzdb_sql::BoundFrom, in_sub: bool) -> Result<()> {
        match from {
            rizzdb_sql::BoundFrom::Subquery { query, .. } => walk_select(query, true),
            rizzdb_sql::BoundFrom::TableFunc { args, .. } => {
                args.iter().try_for_each(|a| walk_expr(a, in_sub))
            }
            _ => Ok(()),
        }
    }
    fn walk_select(s: &BoundSelect, in_sub: bool) -> Result<()> {
        for cte in &s.ctes {
            walk_select(&cte.query, true)?;
            if let Some(rec) = &cte.recursive_term {
                walk_select(rec, true)?;
            }
        }
        if let Some(from) = &s.from {
            walk_from(from, in_sub)?;
        }
        for j in &s.joins {
            walk_from(&j.right, in_sub)?;
            if let Some(on) = &j.on {
                walk_expr(on, in_sub)?;
            }
        }
        for u in &s.unions {
            walk_select(&u.select, in_sub)?;
        }
        statement_exprs(s).try_for_each(|e| walk_expr(e, in_sub))
    }
    walk_select(b, false)
}

/// The error a statement the planner does not cover raises: a full-text call over a join, a
/// grouping error, an aggregate in `WHERE`, or an aggregate nested in another. Run only when
/// planning found no plan, so a covered statement pays nothing for it.
///
/// # Errors
///
/// `InvalidQuery` for the first such shape, in that order.
pub(crate) fn uncovered_error(b: &BoundSelect) -> Result<()> {
    let has = |hit: &dyn Fn(&TypedExpr) -> bool| {
        statement_exprs(b).any(|e| {
            let mut found = false;
            crate::select::walk(e, |n| found |= hit(n));
            found
        })
    };
    if !b.joins.is_empty()
        && has(&|n| matches!(n, TypedExpr::Func { name, .. } if crate::fts::is_fts(name)))
    {
        return Err(invalid(
            "fts_match / MATCH ... AGAINST / bm25 are currently supported on single-table queries",
        ));
    }
    if crate::aggregate::aggregates(b) {
        rizzdb_sql::grouping::AggregatePlan::from_bound(b)?;
    }
    let mut out = Ok(());
    if let Some(f) = &b.filter {
        crate::select::walk(f, |n| {
            if out.is_ok() {
                out = aggregate_call(n).map_or(Ok(()), Err);
            }
        });
    }
    for e in statement_exprs(b) {
        crate::select::walk(e, |n| {
            if out.is_ok() && aggregate_call(n).is_some() {
                n.for_each_child(|c| {
                    crate::select::walk(c, |m| {
                        if out.is_ok() {
                            out = aggregate_call(m).map_or(Ok(()), Err);
                        }
                    });
                });
            }
        });
    }
    out
}

/// The error evaluating `e` row by row raises when it is an aggregate call.
fn aggregate_call(e: &TypedExpr) -> Option<Error> {
    match e {
        TypedExpr::Agg {
            func:
                rizzdb_core::ast::AggFunc::StringAgg | rizzdb_core::ast::AggFunc::StringAggDistinct,
            ..
        } => Some(invalid(
            "aggregate function STRING_AGG is not allowed in this clause",
        )),
        TypedExpr::Agg { .. } => Some(invalid(
            "unexpected unlowered aggregate in typed expression",
        )),
        TypedExpr::Func { name, .. } if rizzdb_sql::grouping::is_agg_func(name) => Some(invalid(
            "aggregate function STRING_AGG is not allowed in this clause",
        )),
        _ => None,
    }
}

fn invalid(message: &str) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: message.to_owned(),
    }
}
