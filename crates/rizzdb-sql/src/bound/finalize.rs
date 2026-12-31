//! Post-bind type finalization and invariant verification for bound queries and expressions.

#[cfg(not(feature = "std"))]
use crate::alloc_prelude::{Box, String, ToOwned, format};

use rizzdb_core::{DataType, Error, Result, Value};

use crate::ir::{BoundFrom, BoundOrderTarget, BoundSelect, ExprType, TypedExpr};

/// Gives each untyped `NULL` the type its context expects (`Text` where nothing does), as
/// PostgreSQL resolves an `unknown` constant, and the node above it the type that follows.
// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
pub(super) fn finalize_select(bs: &mut BoundSelect) {
    for cte in &mut bs.ctes {
        finalize_select(&mut cte.query);
        if let Some(rec) = &mut cte.recursive_term {
            finalize_select(rec);
        }
    }
    if let Some(from) = &mut bs.from {
        finalize_from(from);
    }
    for j in &mut bs.joins {
        finalize_from(&mut j.right);
        if let Some(on) = &mut j.on {
            finalize_expr(on, Some(DataType::Bool));
        }
    }
    for e in bs.filter.iter_mut().chain(bs.having.iter_mut()) {
        finalize_expr(e, Some(DataType::Bool));
    }
    for e in &mut bs.group_by {
        finalize_expr(e, None);
    }
    for p in &mut bs.projections {
        finalize_expr(&mut p.expr, Some(p.data_type));
        // A `UNION` arm's decimal of the column's scale but a lower precision is uncast (its
        // values are the column's): the cast makes the node's type the column's.
        if let Some(dt) = p.expr.data_type()
            && dt != p.data_type
            && dt.is_decimal()
            && p.data_type.is_decimal()
            && dt.decimal_scale_ge(p.data_type)
            && p.data_type.decimal_scale_ge(dt)
        {
            let expr =
                core::mem::replace(&mut p.expr, TypedExpr::Literal(Value::Null, ExprType::Null));
            p.expr = TypedExpr::Cast {
                expr: Box::new(expr),
                target: rizzdb_core::CastTarget::scalar(p.data_type),
            };
        }
    }
    for target in &mut bs.distinct_on {
        if let BoundOrderTarget::Expr(e) = target {
            finalize_expr(e, None);
        }
    }
    for o in &mut bs.order_by {
        if let BoundOrderTarget::Expr(e) = &mut o.target {
            finalize_expr(e, None);
        }
    }
    for e in bs.limit_expr.iter_mut().chain(bs.offset_expr.iter_mut()) {
        finalize_expr(e, Some(DataType::Int64));
    }
    for u in &mut bs.unions {
        finalize_select(&mut u.select);
    }
}

// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
fn finalize_from(from: &mut BoundFrom) {
    match from {
        BoundFrom::Subquery { query, .. } => finalize_select(query),
        BoundFrom::TableFunc { args, .. } => {
            for a in args {
                finalize_expr(a, None);
            }
        }
        BoundFrom::Table { .. } | BoundFrom::CteRef { .. } | BoundFrom::Virtual { .. } => {}
    }
}

/// The type a node's context gives an untyped operand: the other side of a comparison or an
/// arithmetic operator, the result of a `CASE` branch or a `COALESCE`-like argument.
// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
pub(super) fn finalize_expr(e: &mut TypedExpr, expected: Option<DataType>) {
    match e {
        TypedExpr::Literal(Value::Null, ty) if ty.as_data_type().is_none() => {
            *ty = ExprType::Known(expected.unwrap_or(DataType::Text));
        }
        TypedExpr::Cmp { lhs, rhs, .. } => {
            finalize_expr(lhs, rhs.data_type());
            finalize_expr(rhs, lhs.data_type());
        }
        TypedExpr::RowCompare { lhs, rhs, .. } => {
            for (l, r) in lhs.iter_mut().zip(rhs.iter_mut()) {
                finalize_expr(l, r.data_type());
                finalize_expr(r, l.data_type());
            }
        }
        TypedExpr::RowInList { lhs, rows, .. } => {
            for (col_idx, l) in lhs.iter_mut().enumerate() {
                let hint = rows
                    .iter()
                    .find_map(|r| r.get(col_idx).and_then(TypedExpr::data_type));
                finalize_expr(l, hint);
            }
            for row in rows.iter_mut() {
                for (l, r) in lhs.iter().zip(row.iter_mut()) {
                    finalize_expr(r, l.data_type());
                }
            }
        }
        TypedExpr::RowInSet { exprs, values, .. } => {
            for (col_idx, ex) in exprs.iter_mut().enumerate() {
                finalize_expr(ex, values.column_type(col_idx));
            }
        }
        TypedExpr::BinOp { lhs, rhs, ty, .. } => {
            let hint = ty.as_data_type().or(expected);
            finalize_expr(lhs, rhs.data_type().or(hint));
            finalize_expr(rhs, lhs.data_type().or(hint));
            if ty.as_data_type().is_none() {
                let dt = lhs
                    .data_type()
                    .or_else(|| rhs.data_type())
                    .or(expected)
                    .unwrap_or(DataType::Text);
                *ty = ExprType::Known(dt);
            }
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ty,
        } => {
            let result = ty.as_data_type().or(expected);
            let when = match operand {
                Some(o) => {
                    finalize_expr(o, None);
                    o.data_type()
                }
                None => Some(DataType::Bool),
            };
            for (w, t) in branches.iter_mut() {
                finalize_expr(w, when);
                finalize_expr(t, result);
            }
            if let Some(el) = else_expr {
                finalize_expr(el, result);
            }
            if ty.as_data_type().is_none() {
                let dt = result
                    .or_else(|| branches.iter().find_map(|(_, t)| t.data_type()))
                    .or_else(|| else_expr.as_deref().and_then(TypedExpr::data_type))
                    .unwrap_or(DataType::Text);
                *ty = ExprType::Known(dt);
            }
        }
        TypedExpr::Func { name, args, ty }
            if matches!(name.as_str(), "COALESCE" | "NULLIF" | "GREATEST" | "LEAST") =>
        {
            let result = ty.as_data_type().or(expected);
            for a in args.iter_mut() {
                finalize_expr(a, result);
            }
            if ty.as_data_type().is_none() {
                let dt = result
                    .or_else(|| args.iter().find_map(TypedExpr::data_type))
                    .unwrap_or(DataType::Text);
                *ty = ExprType::Known(dt);
            }
        }
        TypedExpr::Func { args, ty, .. } => {
            let arg0_hint = if ty.as_data_type().is_none() {
                expected
            } else {
                None
            };
            for (i, a) in args.iter_mut().enumerate() {
                finalize_expr(a, if i == 0 { arg0_hint } else { None });
            }
            if ty.as_data_type().is_none() {
                let dt = expected
                    .or_else(|| args.first().and_then(TypedExpr::data_type))
                    .unwrap_or(DataType::Text);
                *ty = ExprType::Known(dt);
            }
        }
        TypedExpr::Window {
            args,
            filter,
            over,
            ty,
            ..
        } => {
            let arg0_hint = if ty.as_data_type().is_none() {
                expected
            } else {
                None
            };
            for (i, a) in args.iter_mut().enumerate() {
                finalize_expr(a, if i == 0 { arg0_hint } else { None });
            }
            if let Some(flt) = filter {
                finalize_expr(flt, Some(DataType::Bool));
            }
            for p in &mut over.partition_by {
                finalize_expr(p, None);
            }
            for o in &mut over.order_by {
                finalize_expr(&mut o.expr, None);
            }
            if let Some(frame) = &mut over.frame {
                for b in [&mut frame.start, &mut frame.end] {
                    match b {
                        crate::WindowFrameBound::Preceding(be)
                        | crate::WindowFrameBound::Following(be) => {
                            finalize_expr(be, None);
                        }
                        _ => {}
                    }
                }
            }
            if ty.as_data_type().is_none() {
                let dt = expected
                    .or_else(|| args.first().and_then(TypedExpr::data_type))
                    .unwrap_or(DataType::Text);
                *ty = ExprType::Known(dt);
            }
        }
        TypedExpr::Neg { expr, ty } => {
            finalize_expr(expr, expected);
            if ty.as_data_type().is_none() {
                *ty = expr.expr_type();
            }
        }
        TypedExpr::Exists { subquery, .. } => {
            finalize_select(subquery);
        }
        TypedExpr::ArraySubquery { subquery, ty } => {
            finalize_select(subquery);
            if let Some((_, col_dt)) = subquery.output_schema.first()
                && let Some(arr_dt) = DataType::array_of(*col_dt)
            {
                *ty = arr_dt;
            }
        }
        TypedExpr::InSubquery { expr, subquery, .. } => {
            finalize_select(subquery);
            let col = subquery.output_schema.first().map(|(_, dt)| *dt);
            finalize_expr(expr, col);
        }
        TypedExpr::RowInSubquery {
            exprs, subquery, ..
        } => {
            finalize_select(subquery);
            for (i, ex) in exprs.iter_mut().enumerate() {
                let col = subquery.output_schema.get(i).map(|(_, dt)| *dt);
                finalize_expr(ex, col);
            }
        }
        TypedExpr::ScalarSubquery { subquery, ty } => {
            finalize_select(subquery);
            if ty.as_data_type().is_none() {
                let col = subquery.output_schema.first().map(|(_, dt)| *dt);
                *ty = ExprType::Known(col.or(expected).unwrap_or(DataType::Text));
            }
        }
        _ => e.for_each_child_mut(|c| finalize_expr(c, None)),
    }
}

/// Checks that every expression of `bs` has a concrete type and every output column the type
/// of the expression that produces it.
// recursion-bounded: bound query nesting is bounded by parser Limit::ExprDepth / binder DepthBudget
pub fn check_final_types(bs: &BoundSelect) -> Result<()> {
    for cte in &bs.ctes {
        check_final_types(&cte.query)?;
        if let Some(rec) = &cte.recursive_term {
            check_final_types(rec)?;
        }
    }
    for from in bs.from.iter().chain(bs.joins.iter().map(|j| &j.right)) {
        match from {
            BoundFrom::Subquery { query, .. } => check_final_types(query)?,
            BoundFrom::TableFunc { args, .. } => args.iter().try_for_each(check_expr)?,
            BoundFrom::Table { .. } | BoundFrom::CteRef { .. } | BoundFrom::Virtual { .. } => {}
        }
    }
    let exprs = bs
        .joins
        .iter()
        .filter_map(|j| j.on.as_ref())
        .chain(&bs.filter)
        .chain(&bs.group_by)
        .chain(&bs.having)
        .chain(bs.projections.iter().map(|p| &p.expr))
        .chain(bs.distinct_on.iter().filter_map(|t| match t {
            BoundOrderTarget::Expr(e) => Some(e),
            BoundOrderTarget::OutputSlot(_) => None,
        }))
        .chain(bs.order_by.iter().filter_map(|o| match &o.target {
            BoundOrderTarget::Expr(e) => Some(e),
            BoundOrderTarget::OutputSlot(_) => None,
        }))
        .chain(&bs.limit_expr)
        .chain(&bs.offset_expr);
    for e in exprs {
        check_expr(e)?;
    }
    for p in &bs.projections {
        let produced = p.expr.data_type();
        if produced != Some(p.data_type) {
            return Err(untyped(format!(
                "output column {:?}: described as {:?}, its expression produces {produced:?}",
                p.name, p.data_type
            )));
        }
    }
    for u in &bs.unions {
        check_final_types(&u.select)?;
    }
    Ok(())
}

// recursion-bounded: bound TypedExpr height is bounded by parser Limit::TreeDepth / binder DepthBudget
fn check_expr(e: &TypedExpr) -> Result<()> {
    match e {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::RowInSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => check_final_types(subquery)?,
        _ => {}
    }
    if e.data_type().is_none() {
        return Err(untyped(format!(
            "could not determine the type of {}",
            describe_node(e)
        )));
    }
    let mut res = Ok(());
    e.for_each_child(|c| {
        if res.is_ok() {
            res = check_expr(c);
        }
    });
    res
}

fn describe_node(e: &TypedExpr) -> String {
    match e {
        TypedExpr::UnresolvedColumn(c) => format!("column {:?}", c.column),
        TypedExpr::Literal(v, _) => format!("constant {v:?}"),
        TypedExpr::Param { index, .. } => format!("parameter ${index}"),
        TypedExpr::Func { name, .. } => format!("function {name}"),
        TypedExpr::Case { .. } => "CASE".to_owned(),
        TypedExpr::BinOp { op, .. } => format!("operator {op:?}"),
        TypedExpr::Neg { .. } => "negation".to_owned(),
        TypedExpr::ScalarSubquery { .. } => "scalar subquery".to_owned(),
        other => format!("{other:?}").chars().take(80).collect(),
    }
}

fn untyped(message: String) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message,
    }
}
