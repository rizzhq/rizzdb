//! Statement rules both engines raise before running a statement.

use rizzdb_core::{Error, Result};
use rizzdb_sql::{BoundOrderTarget, BoundSelect, TypedExpr};

fn statement_exprs(b: &BoundSelect) -> impl Iterator<Item = &TypedExpr> {
    b.filter
        .iter()
        .chain(&b.group_by)
        .chain(&b.having)
        .chain(b.projections.iter().map(|p| &p.expr))
        .chain(b.order_by.iter().filter_map(|o| match &o.target {
            BoundOrderTarget::Expr(e) => Some(e),
            BoundOrderTarget::OutputSlot(_) => None,
        }))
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
            _ if subquery_of(e).is_some() => {}
            _ => e.for_each_child(|c| reads(c, local, outer)),
        }
    }
    fn walk(e: &TypedExpr, in_sub: bool) -> Result<()> {
        if let Some(sub) = subquery_of(e) {
            if let TypedExpr::InSubquery { expr, .. } = e {
                walk(expr, in_sub)?;
            }
            return statement_exprs(sub).try_for_each(|x| walk(x, true));
        }
        let arg = match e {
            TypedExpr::Agg { arg: Some(arg), .. } => Some(&**arg),
            TypedExpr::Func { name, args, .. } if rizzdb_sql::grouping::is_agg_func(name) => {
                args.first()
            }
            _ => None,
        };
        if in_sub && let Some(arg) = arg {
            let (mut local, mut outer) = (false, false);
            reads(arg, &mut local, &mut outer);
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
                res = walk(c, in_sub);
            }
        });
        res
    }
    statement_exprs(b).try_for_each(|e| walk(e, false))
}
