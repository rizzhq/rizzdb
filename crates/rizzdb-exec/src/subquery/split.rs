//! Correlated subquery splitting and hoisting (`split_correlated`, `split_aggregate`,
//! `pull_correlated`, `pull_guarded`).

use rizzdb_core::DataType;
use rizzdb_sql::{
    BoundFrom, BoundOrderTarget, BoundProjection, BoundSelect, ColumnBinding, ExprType, JoinKind,
    ScopeId, SlotId, TypedExpr,
};

use super::apply::visit_at;
use super::cte::{for_each_expr, for_each_expr_mut, subquery_mut, subquery_of};

/// Whether a clause of `s` holds a subquery that reads `s`'s row.
pub(crate) fn correlated_in(s: &BoundSelect) -> bool {
    let mut found = false;
    for_each_expr(s, &mut |e| found |= has_correlated(e));
    found
}

pub(crate) fn has_correlated(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| found |= is_correlated(n));
    found
}

/// Visits every direct child of `e`, passing `child_guard = true` for operands evaluated only
/// when an earlier short-circuit condition (`AND`, `OR`, `CASE`, `COALESCE`) passes.
fn for_each_short_circuit_child(
    e: &TypedExpr,
    in_guard: bool,
    f: &mut impl FnMut(&TypedExpr, bool),
) {
    match e {
        TypedExpr::And(a, b) | TypedExpr::Or(a, b) => {
            f(a, in_guard);
            f(b, true);
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            if let Some(op) = operand {
                f(op, in_guard);
            }
            for (i, (w, t)) in branches.iter().enumerate() {
                f(w, in_guard || i > 0 || operand.is_some());
                f(t, true);
            }
            if let Some(el) = else_expr {
                f(el, true);
            }
        }
        TypedExpr::Func { name, args, .. } if name.eq_ignore_ascii_case("COALESCE") => {
            for (i, a) in args.iter().enumerate() {
                f(a, in_guard || i > 0);
            }
        }
        _ => e.for_each_child(|c| f(c, in_guard)),
    }
}

/// Mutable twin of [`for_each_short_circuit_child`].
fn for_each_short_circuit_child_mut(
    e: &mut TypedExpr,
    in_guard: bool,
    f: &mut impl FnMut(&mut TypedExpr, bool),
) {
    match e {
        TypedExpr::And(a, b) | TypedExpr::Or(a, b) => {
            f(a, in_guard);
            f(b, true);
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            let has_op = operand.is_some();
            if let Some(op) = operand {
                f(op, in_guard);
            }
            for (i, (w, t)) in branches.iter_mut().enumerate() {
                f(w, in_guard || i > 0 || has_op);
                f(t, true);
            }
            if let Some(el) = else_expr {
                f(el, true);
            }
        }
        TypedExpr::Func { name, args, .. } if name.eq_ignore_ascii_case("COALESCE") => {
            for (i, a) in args.iter_mut().enumerate() {
                f(a, in_guard || i > 0);
            }
        }
        _ => e.for_each_child_mut(|c| f(c, in_guard)),
    }
}

/// Whether `e` holds a correlated or lazy uncorrelated subquery outside every aggregate's argument.
fn outside_aggregates(e: &TypedExpr, in_guard: bool) -> bool {
    if is_correlated(e) {
        return true;
    }
    if let Some(q) = subquery_of(e) {
        if q.outer_refs.is_empty() && (in_guard || q.is_volatile()) {
            return true;
        }
        return match e {
            TypedExpr::InSubquery { expr, .. } => outside_aggregates(expr, in_guard),
            TypedExpr::RowInSubquery { exprs, .. } => {
                exprs.iter().any(|x| outside_aggregates(x, in_guard))
            }
            _ => false,
        };
    }
    if matches!(e, TypedExpr::Agg { .. })
        || matches!(e, TypedExpr::Func { name, .. } if rizzdb_sql::grouping::is_agg_func(name))
    {
        return false;
    }
    let mut found = false;
    for_each_short_circuit_child(e, in_guard, &mut |c, g| {
        if !found {
            found = outside_aggregates(c, g);
        }
    });
    found
}

pub(crate) fn is_correlated(e: &TypedExpr) -> bool {
    subquery_of(e).is_some_and(|q| !q.outer_refs.is_empty())
}

/// Single-authority predicate for expressions requiring `Apply` or `CorrelatedLeftJoin`
/// evaluation (correlated subqueries, volatile uncorrelated subqueries, or uncorrelated subqueries
/// nested inside short-circuit operators `CASE`/`AND`/`OR`/`COALESCE`). Shared by `split.rs` and
/// `apply.rs` so planner routing and join splitting can never diverge.
pub(crate) fn needs_apply_eval(e: &TypedExpr) -> bool {
    has_correlated(e) || expr_has_lazy_uncorrelated(e, false)
}

/// Splits an `AND` predicate into `(leading_inner, outer_apply_chain)`:
/// - If `expr` contains any lazy/guarded uncorrelated subquery (`expr_has_lazy_uncorrelated`),
///   keeps the whole expression together as `outer_apply_chain` so every guard stays paired with
///   its guarded uncorrelated subquery.
/// - Otherwise keeps only leading non-apply conjuncts in `leading_inner` and combines the first
///   apply conjunct plus every subsequent conjunct into one `AND` chain so left-to-right
///   short-circuiting holds across correlated and fallible clauses.
fn split_apply_conjuncts(expr: TypedExpr) -> (Vec<TypedExpr>, Option<TypedExpr>) {
    if expr_has_lazy_uncorrelated(&expr, false) {
        return (Vec::new(), Some(expr));
    }
    let mut parts = Vec::new();
    crate::decorrelate::conjuncts(expr, &mut parts);
    let first = parts
        .iter()
        .position(needs_apply_eval)
        .unwrap_or(parts.len());
    let tail = parts.split_off(first);
    (parts, rizzdb_sql::combine_typed_conjuncts(tail))
}

/// Isolates the join prefix `0..split_len` into a derived `\0ljoin` table while preserving
/// trailing joins and rebuilding `input_scope` on both inner and outer selects.
fn split_join_prefix(
    s: &BoundSelect,
    columns: &[(String, DataType)],
    split_len: usize,
) -> Option<(BoundSelect, Vec<(String, DataType)>)> {
    if s.joins[split_len..].iter().any(|j| {
        // scope: planner bail-out, not a scoping rule (derived prefix renames slots to c0..).
        j.natural || !j.using.is_empty()
    }) {
        return None;
    }
    let mut s0 = s.clone();
    s0.joins.truncate(split_len);
    s0.rebuild_input_scope_from_relations();
    s0.filter = None;
    s0.group_by.clear();
    s0.having = None;
    s0.order_by.clear();
    s0.limit = None;
    s0.offset = None;
    s0.limit_expr = None;
    s0.offset_expr = None;
    s0.fetch_with_ties = false;
    s0.distinct = false;
    s0.distinct_on.clear();
    s0.wildcard = false;
    let prefix_types = crate::decorrelate::slot_types(&s0)?;
    let projections: Vec<BoundProjection> = prefix_types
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
    let derived_columns: Vec<(String, DataType)> = projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    s0.projections = projections;
    s0.output_schema = derived_columns.clone();
    let mut s1 = s.clone();
    s1.replace_from_prefix(
        s0,
        "\u{0}ljoin",
        derived_columns,
        s.joins[split_len..].to_vec(),
    );
    debug_assert!(
        s1.verify_invariants().is_ok(),
        "split_join_prefix violated BoundSelect invariants: {:?}",
        s1.verify_invariants()
    );
    Some((s1, columns.to_vec()))
}

/// `s` as the derived table of its `FROM` columns through its `WHERE` conjuncts without a
/// correlated subquery, followed by a column per correlated subquery, read by `s`'s clauses in
/// their place.
pub(crate) fn split_correlated(
    s: &BoundSelect,
    columns: &[(String, DataType)],
) -> Option<(BoundSelect, Vec<(String, DataType)>)> {
    if !s.unions.is_empty()
        || s.group_by.iter().any(needs_apply_eval)
        || s.limit_expr
            .iter()
            .chain(s.offset_expr.iter())
            .any(needs_apply_eval)
        || s.joins.iter().any(|j| {
            matches!(
                j.kind,
                JoinKind::Semi | JoinKind::Anti | JoinKind::Right | JoinKind::Full
            ) && j.on.as_ref().is_some_and(needs_apply_eval)
        })
    {
        return None;
    }
    if let Some(left_idx) = s
        .joins
        .iter()
        .position(|j| j.kind == JoinKind::Left && j.on.as_ref().is_some_and(needs_apply_eval))
    {
        let split_len = if s.joins[..left_idx]
            .iter()
            .any(|j| j.on.as_ref().is_some_and(needs_apply_eval))
        {
            left_idx
        } else {
            left_idx + 1
        };
        return split_join_prefix(s, columns, split_len);
    }
    // Never hoist an `INNER JOIN`'s correlated/lazy `ON` predicate into outer `WHERE` past any
    // subsequent join (`RIGHT`/`FULL` NULL-pads the left side; `INNER`/`LEFT`/`SEMI`/`ANTI`
    // can fan out volatile expressions or evaluate fallible `ON` predicates before the hoisted
    // filter). Isolate the prefix through the earliest such `INNER JOIN` into a derived subquery
    // instead.
    if let Some(inner_idx) = s.joins.iter().enumerate().position(|(idx, j)| {
        idx + 1 < s.joins.len()
            && j.kind == JoinKind::Inner
            && j.on.as_ref().is_some_and(needs_apply_eval)
    }) {
        return split_join_prefix(s, columns, inner_idx + 1);
    }
    let types = if s.from.is_none() && s.joins.is_empty() {
        Vec::new()
    } else {
        crate::decorrelate::slot_types(s)?
    };
    let width = types.len();
    let aggregates = crate::aggregate::aggregates(s);
    let mut s0 = s.clone();
    let mut s1 = s.clone();
    let mut pulled: Vec<(TypedExpr, DataType)> = Vec::new();
    let mut ok = true;
    let mut pull = |e: &mut TypedExpr, ok: &mut bool| pull_correlated(e, width, &mut pulled, ok);
    let mut inner = Vec::new();
    let mut outer = Vec::new();
    // Safe to hoist `INNER JOIN` correlated/lazy `ON` conjuncts to `WHERE` because no subsequent
    // join follows any such `INNER JOIN` (isolated above).
    for j in &mut s0.joins {
        if j.kind == JoinKind::Inner
            && j.on.as_ref().is_some_and(needs_apply_eval)
            && let Some(on_expr) = j.on.take()
        {
            let (plain_on, rem) = split_apply_conjuncts(on_expr);
            j.on = rizzdb_sql::combine_typed_conjuncts(plain_on);
            if let Some(mut rem) = rem {
                pull(&mut rem, &mut ok);
                outer.push(rem);
            }
        }
    }
    if let Some(f) = s1.filter.take() {
        let (leading, rem) = split_apply_conjuncts(f);
        inner.extend(leading);
        if let Some(mut rem) = rem {
            pull(&mut rem, &mut ok);
            outer.push(rem);
        }
    }
    let pulled_row_filter = !outer.is_empty();
    s1.filter = rizzdb_sql::combine_typed_conjuncts(outer);
    let in_select = s1.projections.iter().any(|p| needs_apply_eval(&p.expr))
        || s1.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => needs_apply_eval(e),
            BoundOrderTarget::OutputSlot(_) => false,
        });
    let in_having = s.having.as_ref().is_some_and(needs_apply_eval);
    // A correlated subquery inside an aggregate's argument reads the rows the statement
    // aggregates: it is pulled below the aggregation like any row's subquery. One outside an
    // aggregate reads the statement's groups.
    let per_group = s1
        .projections
        .iter()
        .any(|p| outside_aggregates(&p.expr, false))
        || s1
            .having
            .as_ref()
            .is_some_and(|h| outside_aggregates(h, false))
        || s1.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => outside_aggregates(e, false),
            BoundOrderTarget::OutputSlot(_) => false,
        });
    let any_post_filter_sub = s1
        .projections
        .iter()
        .any(|p| crate::decorrelate::has_subquery(&p.expr))
        || s1
            .having
            .as_ref()
            .is_some_and(crate::decorrelate::has_subquery)
        || s1.order_by.iter().any(|o| match &o.target {
            BoundOrderTarget::Expr(e) => crate::decorrelate::has_subquery(e),
            BoundOrderTarget::OutputSlot(_) => false,
        });
    if pulled_row_filter && any_post_filter_sub {
        if !ok || pulled.is_empty() {
            return None;
        }
        // Isolate the correlated row-level `WHERE` (and `INNER JOIN ON`) into a derived table so
        // `SELECT`/`HAVING`/`ORDER BY` subqueries only execute for rows surviving the `WHERE`
        // filter (and aggregating queries can subsequently run `split_aggregate`).
        let base_projections: Vec<BoundProjection> = types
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
        let base_columns: Vec<(String, DataType)> = base_projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        let mut s0_projections = base_projections.clone();
        for (e, data_type) in pulled {
            s0_projections.push(BoundProjection {
                name: format!("c{}", s0_projections.len()),
                expr: e,
                data_type,
            });
        }
        let s0_columns: Vec<(String, DataType)> = s0_projections
            .iter()
            .map(|p| (p.name.clone(), p.data_type))
            .collect();
        s0.filter = rizzdb_sql::combine_typed_conjuncts(inner);
        s0.group_by.clear();
        s0.having = None;
        s0.projections = s0_projections;
        s0.order_by.clear();
        s0.limit = None;
        s0.offset = None;
        s0.limit_expr = None;
        s0.offset_expr = None;
        s0.fetch_with_ties = false;
        s0.distinct = false;
        s0.distinct_on.clear();
        s0.wildcard = false;
        s0.output_schema = s0_columns.clone();

        let mut s_mid = s0.clone();
        s_mid.set_derived_from(s0, "\u{0}apply", s0_columns);
        s_mid.filter = s1.filter.take();
        s_mid.projections = base_projections;
        s_mid.output_schema = base_columns.clone();

        s1.set_derived_from(s_mid, "\u{0}wfilt", base_columns);
        debug_assert!(
            s1.verify_invariants().is_ok(),
            "split_correlated(wfilt) violated BoundSelect invariants: {:?}",
            s1.verify_invariants()
        );
        return Some((s1, columns.to_vec()));
    }
    if (in_select || in_having) && aggregates && per_group {
        return split_aggregate(s, columns);
    }
    let distinct_on_order_idx: Vec<Option<usize>> = s1
        .distinct_on
        .iter()
        .map(|d| s1.order_by.iter().position(|o| o.target == *d))
        .collect();
    for p in &mut s1.projections {
        pull(&mut p.expr, &mut ok);
    }
    if let Some(h) = &mut s1.having {
        pull(h, &mut ok);
    }
    for o in &mut s1.order_by {
        if let BoundOrderTarget::Expr(e) = &mut o.target {
            pull(e, &mut ok);
        }
    }
    for (d, ord_idx) in s1.distinct_on.iter_mut().zip(distinct_on_order_idx) {
        if let Some(i) = ord_idx {
            *d = s1.order_by[i].target.clone();
        } else if let BoundOrderTarget::Expr(e) = d {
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
    s0.filter = rizzdb_sql::combine_typed_conjuncts(inner);
    s0.group_by.clear();
    s0.having = None;
    s0.projections = projections;
    s0.order_by.clear();
    s0.limit = None;
    s0.offset = None;
    s0.limit_expr = None;
    s0.offset_expr = None;
    s0.fetch_with_ties = false;
    s0.distinct = false;
    s0.distinct_on.clear();
    s0.wildcard = false;
    s0.output_schema = derived_columns.clone();
    s1.set_derived_from(s0, "\u{0}apply", derived_columns);
    debug_assert!(
        s1.verify_invariants().is_ok(),
        "split_correlated violated BoundSelect invariants: {:?}",
        s1.verify_invariants()
    );
    Some((s1, columns.to_vec()))
}

/// `s`, which aggregates, as its aggregation (a derived table of its other outputs and the
/// grouped columns its correlated subqueries read) followed by the subqueries over its rows.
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
    agg.fetch_with_ties = false;
    agg.distinct = false;
    agg.distinct_on.clear();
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
    let rebind_subquery = |agg: &mut BoundSelect,
                           carried: &mut Vec<(usize, usize)>,
                           e: &TypedExpr|
     -> Option<TypedExpr> {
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
            for_each_expr_mut(q, &mut |x| move_slots(x, n + 1, carried));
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
    let has_any = |e: &TypedExpr| has_correlated(e) || expr_has_lazy_uncorrelated(e, false);
    let rebind_expr = |agg: &mut BoundSelect,
                       carried: &mut Vec<(usize, usize)>,
                       e: &mut TypedExpr,
                       defer_post_agg: bool|
     -> bool {
        let mut ok = true;
        rebind_group_expr(
            e,
            agg,
            carried,
            &|agg, carried, sub| rebind_subquery(agg, carried, sub),
            false,
            defer_post_agg,
            &mut ok,
        );
        ok
    };
    // `HAVING` conjuncts from the first correlated/lazy subquery onward filter the aggregation's
    // rows on `s2` as one `AND` chain so left-to-right short-circuiting is preserved.
    let mut having = Vec::new();
    let mut after = Vec::new();
    if let Some(h) = agg.having.take() {
        let (leading, rem) = split_apply_conjuncts(h);
        having.extend(leading);
        if let Some(mut rem) = rem {
            if !rebind_expr(&mut agg, &mut carried, &mut rem, true) {
                return None;
            }
            after.push(rem);
        }
    }
    agg.having = rizzdb_sql::combine_typed_conjuncts(having);
    let defer_post_having = !after.is_empty();
    let mut projections = Vec::with_capacity(s.projections.len());
    for p in &s.projections {
        let expr = if has_any(&p.expr) || defer_post_having {
            let mut e = p.expr.clone();
            if !rebind_expr(&mut agg, &mut carried, &mut e, defer_post_having) {
                return None;
            }
            e
        } else if let TypedExpr::Column(b) = &p.expr
            && b.depth == 0
            && let Some(&(_, at)) = carried.iter().find(|&&(slot, _)| slot == b.slot.0)
        {
            column(at, p.data_type)
        } else {
            let at = agg.projections.len();
            let c = carry(&mut agg, p.expr.clone(), p.data_type);
            if let TypedExpr::Column(b) = &p.expr
                && b.depth == 0
            {
                carried.push((b.slot.0, at));
            }
            c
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
            BoundOrderTarget::Expr(e) if has_any(e) || defer_post_having => {
                let mut e = e.clone();
                if !rebind_expr(&mut agg, &mut carried, &mut e, defer_post_having) {
                    return None;
                }
                BoundOrderTarget::Expr(e)
            }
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
    let mut distinct_on = Vec::with_capacity(s.distinct_on.len());
    for d in &s.distinct_on {
        if let Some(i) = s.order_by.iter().position(|o| o.target == *d) {
            distinct_on.push(order_by[i].target.clone());
        } else {
            let target = match d {
                BoundOrderTarget::OutputSlot(k) => BoundOrderTarget::OutputSlot(*k),
                BoundOrderTarget::Expr(e) if has_any(e) || defer_post_having => {
                    let mut e = e.clone();
                    if !rebind_expr(&mut agg, &mut carried, &mut e, defer_post_having) {
                        return None;
                    }
                    BoundOrderTarget::Expr(e)
                }
                BoundOrderTarget::Expr(e) => {
                    let data_type = e.data_type().unwrap_or(DataType::Int64);
                    BoundOrderTarget::Expr(carry(&mut agg, e.clone(), data_type))
                }
            };
            distinct_on.push(target);
        }
    }
    let derived_columns: Vec<(String, DataType)> = agg
        .projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    agg.output_schema = derived_columns.clone();
    let mut s2 = s.clone();
    s2.set_derived_from(agg, "\u{0}group", derived_columns);
    s2.filter = rizzdb_sql::combine_typed_conjuncts(after);
    s2.group_by.clear();
    s2.having = None;
    s2.projections = projections;
    s2.distinct_on = distinct_on;
    s2.order_by = order_by;
    debug_assert!(
        s2.verify_invariants().is_ok(),
        "split_aggregate violated BoundSelect invariants: {:?}",
        s2.verify_invariants()
    );
    Some((s2, columns.to_vec()))
}

/// Whether `e` reads any current-scope column (`depth == 0`) or aggregate expression.
fn reads_group_state(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| match n {
        TypedExpr::Column(b) if b.depth == 0 => found = true,
        TypedExpr::Agg { .. } => found = true,
        TypedExpr::Func { name, .. } if rizzdb_sql::grouping::is_agg_func(name) => found = true,
        _ => {}
    });
    found
}

/// Rewrites `e` to run over the output of `agg`: correlated subqueries are rebound to `agg`'s
/// carried group columns, lazy uncorrelated subqueries remain in the outer query, and
/// non-subquery subexpressions reading `depth == 0` columns or aggregates are carried out of `agg`.
/// When `defer_post_agg` is true, compound expressions (division, volatile calls, uncorrelated
/// subqueries) stay on the post-`HAVING` outer `SELECT` and only atomic group keys / aggregates
/// are pushed into `agg.projections`.
fn rebind_group_expr<F>(
    e: &mut TypedExpr,
    agg: &mut BoundSelect,
    carried: &mut Vec<(usize, usize)>,
    rebind_sub: &F,
    in_guard: bool,
    defer_post_agg: bool,
    ok: &mut bool,
) where
    F: Fn(&mut BoundSelect, &mut Vec<(usize, usize)>, &TypedExpr) -> Option<TypedExpr>,
{
    if !*ok {
        return;
    }
    if is_correlated(e) {
        match e {
            TypedExpr::InSubquery { expr, .. } => {
                rebind_group_expr(expr, agg, carried, rebind_sub, in_guard, defer_post_agg, ok);
                if !*ok {
                    return;
                }
            }
            TypedExpr::RowInSubquery { exprs, .. } => {
                for ex in exprs.iter_mut() {
                    rebind_group_expr(ex, agg, carried, rebind_sub, in_guard, defer_post_agg, ok);
                    if !*ok {
                        return;
                    }
                }
            }
            _ => {}
        }
        match rebind_sub(agg, carried, e) {
            Some(r) => *e = r,
            None => *ok = false,
        }
        return;
    }
    if subquery_of(e).is_some() {
        match e {
            TypedExpr::InSubquery { expr, .. } => {
                rebind_group_expr(expr, agg, carried, rebind_sub, in_guard, defer_post_agg, ok);
            }
            TypedExpr::RowInSubquery { exprs, .. } => {
                for ex in exprs.iter_mut() {
                    rebind_group_expr(ex, agg, carried, rebind_sub, in_guard, defer_post_agg, ok);
                    if !*ok {
                        return;
                    }
                }
            }
            _ => {}
        }
        return;
    }
    if !has_correlated(e) && !expr_has_lazy_uncorrelated(e, in_guard) {
        if !reads_group_state(e) {
            return;
        }
        if let TypedExpr::Column(b) = e
            && b.depth == 0
        {
            let (slot, dt) = (b.slot.0, b.data_type);
            if let Some(&(_, at)) = carried.iter().find(|&&(s, _)| s == slot) {
                *e = TypedExpr::Column(ColumnBinding {
                    scope: ScopeId(0),
                    slot: SlotId(at),
                    depth: 0,
                    data_type: dt,
                });
                return;
            }
            let at = agg.projections.len();
            agg.projections.push(BoundProjection {
                name: format!("c{at}"),
                expr: e.clone(),
                data_type: dt,
            });
            carried.push((slot, at));
            *e = TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(at),
                depth: 0,
                data_type: dt,
            });
            return;
        }
        let is_agg_leaf = matches!(e, TypedExpr::Agg { .. })
            || matches!(e, TypedExpr::Func { name, .. } if rizzdb_sql::grouping::is_agg_func(name));
        if (!defer_post_agg && !in_guard) || is_agg_leaf || agg.group_by.contains(e) {
            let Some(dt) = e.data_type() else {
                *ok = false;
                return;
            };
            let at = agg.projections.len();
            agg.projections.push(BoundProjection {
                name: format!("c{at}"),
                expr: e.clone(),
                data_type: dt,
            });
            *e = TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(at),
                depth: 0,
                data_type: dt,
            });
            return;
        }
    }
    if matches!(e, TypedExpr::Agg { .. } | TypedExpr::Window { .. })
        || matches!(e, TypedExpr::Func { name, .. } if rizzdb_sql::grouping::is_agg_func(name))
    {
        *ok = false;
        return;
    }
    for_each_short_circuit_child_mut(e, in_guard, &mut |c, g| {
        rebind_group_expr(c, agg, carried, rebind_sub, g, defer_post_agg, ok);
    });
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

/// Whether `s` holds any uncorrelated subquery inside a short-circuit branch (`CASE`, `AND` rhs,
/// `OR` rhs, `COALESCE` arg `1..`) or any volatile uncorrelated subquery that must not be
/// evaluated eagerly before the outer query.
pub(crate) fn has_lazy_uncorrelated(s: &BoundSelect) -> bool {
    let mut found = false;
    for_each_expr(s, &mut |e| found |= expr_has_lazy_uncorrelated(e, false));
    found
}

pub(crate) fn expr_is_pure_infallible(e: &TypedExpr) -> bool {
    match e {
        TypedExpr::Column(_) | TypedExpr::Literal(_, _) | TypedExpr::Param { .. } => true,
        TypedExpr::IsNull(x) | TypedExpr::Not(x) | TypedExpr::InSet { expr: x, .. } => {
            expr_is_pure_infallible(x)
        }
        TypedExpr::And(a, b) | TypedExpr::Or(a, b) => {
            expr_is_pure_infallible(a) && expr_is_pure_infallible(b)
        }
        TypedExpr::Cmp { lhs: a, rhs: b, .. } => {
            matches!(
                (a.expr_type().as_data_type(), b.expr_type().as_data_type()),
                (Some(ta), Some(tb))
                    if ta == tb && !matches!(ta, DataType::Json | DataType::Array(_))
            ) && expr_is_pure_infallible(a)
                && expr_is_pure_infallible(b)
        }
        TypedExpr::Like {
            expr: a,
            pattern: b,
            ..
        } => {
            a.expr_type().as_data_type() == Some(DataType::Text)
                && b.expr_type().as_data_type() == Some(DataType::Text)
                && expr_is_pure_infallible(a)
                && expr_is_pure_infallible(b)
        }
        TypedExpr::Cast { expr, target } => {
            matches!(
                target,
                rizzdb_core::CastTarget::Scalar {
                    data_type,
                    bound: None,
                } if expr
                    .expr_type()
                    .as_data_type()
                    .is_some_and(|src| src.is_lossless_cast_to(*data_type))
            ) && expr_is_pure_infallible(expr)
        }
        TypedExpr::Func { name, args, .. } => {
            let arg_types: Vec<Option<DataType>> =
                args.iter().map(|a| a.expr_type().as_data_type()).collect();
            crate::funcs::is_pure_infallible_call(name, &arg_types)
                && args.iter().all(expr_is_pure_infallible)
        }
        _ => false,
    }
}

pub(crate) fn from_is_pure_infallible(f: &BoundFrom) -> bool {
    match f {
        BoundFrom::Table { .. } | BoundFrom::CteRef { .. } | BoundFrom::Virtual { .. } => true,
        BoundFrom::Subquery { query, .. } => select_is_pure_infallible(query),
        BoundFrom::TableFunc { .. } => false,
    }
}

pub(crate) fn select_is_pure_infallible(q: &BoundSelect) -> bool {
    if !q.ctes.is_empty()
        || !q.unions.is_empty()
        || !q.group_by.is_empty()
        || !q.locking.is_empty()
        || q.having.is_some()
        || q.limit_expr.is_some()
        || q.offset_expr.is_some()
    {
        return false;
    }
    if q.from.as_ref().is_some_and(|f| !from_is_pure_infallible(f)) {
        return false;
    }
    if q.joins.iter().any(|j| {
        !from_is_pure_infallible(&j.right)
            || j.on.as_ref().is_some_and(|e| !expr_is_pure_infallible(e))
    }) {
        return false;
    }
    if q.filter
        .as_ref()
        .is_some_and(|e| !expr_is_pure_infallible(e))
    {
        return false;
    }
    q.projections
        .iter()
        .all(|p| expr_is_pure_infallible(&p.expr))
        && q.distinct_on.iter().all(|t| match t {
            BoundOrderTarget::OutputSlot(_) => true,
            BoundOrderTarget::Expr(e) => expr_is_pure_infallible(e),
        })
        && q.order_by.iter().all(|o| match &o.target {
            BoundOrderTarget::OutputSlot(_) => true,
            BoundOrderTarget::Expr(e) => expr_is_pure_infallible(e),
        })
}

fn uncorrelated_needs_lazy_in_guard(e: &TypedExpr, q: &BoundSelect) -> bool {
    match e {
        TypedExpr::ScalarSubquery { .. } | TypedExpr::ArraySubquery { .. } => true,
        TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::RowInSubquery { .. } => !select_is_pure_infallible(q),
        _ => true,
    }
}

fn expr_has_lazy_uncorrelated(e: &TypedExpr, in_guard: bool) -> bool {
    if let Some(q) = subquery_of(e) {
        if q.outer_refs.is_empty()
            && (q.is_volatile() || (in_guard && uncorrelated_needs_lazy_in_guard(e, q)))
        {
            return true;
        }
        return match e {
            TypedExpr::InSubquery { expr, .. } => expr_has_lazy_uncorrelated(expr, in_guard),
            TypedExpr::RowInSubquery { exprs, .. } => exprs
                .iter()
                .any(|x| expr_has_lazy_uncorrelated(x, in_guard)),
            _ => false,
        };
    }
    let mut found = false;
    for_each_short_circuit_child(e, in_guard, &mut |c, g| {
        if !found {
            found = expr_has_lazy_uncorrelated(c, g);
        }
    });
    found
}

/// Whether `e` is a correlated subquery OR a volatile/guarded subquery that must be evaluated
/// lazily via `Apply`.
pub(crate) fn is_apply_subquery(e: &TypedExpr, guarded: bool) -> bool {
    subquery_of(e).is_some_and(|q| {
        !q.outer_refs.is_empty()
            || q.is_volatile()
            || (guarded && uncorrelated_needs_lazy_in_guard(e, q))
    })
}

/// Configuration for guarded subquery extraction (`pull_correlated`, `pull_correlated_guarded`,
/// and DML `pull_all_guarded`).
#[derive(Clone, Copy)]
struct PullMode {
    width: usize,
    implicit_guard: bool,
    pull_all: bool,
}

impl PullMode {
    fn has_target(self, expr: &TypedExpr, guarded: bool) -> bool {
        if self.pull_all {
            crate::decorrelate::has_subquery(expr)
        } else {
            has_correlated(expr) || expr_has_lazy_uncorrelated(expr, guarded)
        }
    }

    fn branches_have(self, bs: &[(TypedExpr, TypedExpr)], else_has: bool) -> bool {
        else_has
            || bs
                .iter()
                .any(|(w, t)| self.has_target(w, true) || self.has_target(t, true))
    }

    fn with_pull_all(self) -> Self {
        Self {
            pull_all: true,
            ..self
        }
    }

    fn pull(
        self,
        e: &mut TypedExpr,
        pulled: &mut Vec<(TypedExpr, DataType)>,
        guard: Option<&[TypedExpr]>,
        ok: &mut bool,
    ) {
        let in_guard = self.implicit_guard || guard.is_some_and(|g| !g.is_empty());
        if !*ok || !self.has_target(e, in_guard) {
            return;
        }
        if (self.pull_all && subquery_of(e).is_some()) || is_apply_subquery(e, in_guard) {
            match e {
                TypedExpr::InSubquery { expr, .. } => {
                    self.with_pull_all().pull(expr, pulled, guard, ok);
                    if !*ok {
                        return;
                    }
                }
                TypedExpr::RowInSubquery { exprs, .. } => {
                    for ex in exprs.iter_mut() {
                        self.with_pull_all().pull(ex, pulled, guard, ok);
                        if !*ok {
                            return;
                        }
                    }
                }
                _ => {}
            }
            let (Some(data_type), Some(guard)) = (correlated_type(e), guard) else {
                *ok = false;
                return;
            };
            let slot = self.width + pulled.len();
            let column = TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(slot),
                depth: 0,
                data_type,
            });
            let sub = std::mem::replace(e, column);
            let value = match guard
                .iter()
                .cloned()
                .reduce(|x, y| TypedExpr::And(Box::new(x), Box::new(y)))
            {
                None => sub,
                Some(g) => TypedExpr::Case {
                    operand: None,
                    branches: vec![(g, sub)],
                    else_expr: None,
                    ty: ExprType::Known(data_type),
                },
            };
            pulled.push((value, data_type));
            return;
        }
        match e {
            TypedExpr::And(a, b) => {
                let later = self.has_target(b, true);
                if later {
                    self.with_pull_all().pull(a, pulled, guard, ok);
                } else {
                    self.pull(a, pulled, guard, ok);
                }
                pull_volatile_guard(a, later, self.width, pulled, guard, ok);
                let inner = extend(guard, taken_unless(a, false));
                self.pull(b, pulled, inner.as_deref(), ok);
            }
            TypedExpr::Or(a, b) => {
                let later = self.has_target(b, true);
                if later {
                    self.with_pull_all().pull(a, pulled, guard, ok);
                } else {
                    self.pull(a, pulled, guard, ok);
                }
                pull_volatile_guard(a, later, self.width, pulled, guard, ok);
                let inner = extend(guard, taken_unless(a, true));
                self.pull(b, pulled, inner.as_deref(), ok);
            }
            TypedExpr::Case {
                operand,
                branches,
                else_expr,
                ..
            } => self.pull_case(
                operand.as_deref_mut(),
                branches,
                else_expr.as_deref_mut(),
                pulled,
                guard,
                ok,
            ),
            TypedExpr::Func { name, args, .. } if name.eq_ignore_ascii_case("COALESCE") => {
                let mut path = guard.map(<[TypedExpr]>::to_vec);
                for idx in 0..args.len() {
                    let later = args[idx + 1..].iter().any(|x| self.has_target(x, true));
                    if later {
                        self.with_pull_all()
                            .pull(&mut args[idx], pulled, path.as_deref(), ok);
                    } else {
                        self.pull(&mut args[idx], pulled, path.as_deref(), ok);
                    }
                    pull_volatile_guard(
                        &mut args[idx],
                        later,
                        self.width,
                        pulled,
                        path.as_deref(),
                        ok,
                    );
                    let is_null =
                        guard_condition(&args[idx]).map(|x| TypedExpr::IsNull(Box::new(x)));
                    path = extend(path.as_deref(), is_null);
                }
            }
            _ => e.for_each_child_mut(|c| self.pull(c, pulled, guard, ok)),
        }
    }

    fn pull_case(
        self,
        operand: Option<&mut TypedExpr>,
        branches: &mut [(TypedExpr, TypedExpr)],
        else_expr: Option<&mut TypedExpr>,
        pulled: &mut Vec<(TypedExpr, DataType)>,
        guard: Option<&[TypedExpr]>,
        ok: &mut bool,
    ) {
        let else_has = else_expr
            .as_deref()
            .is_some_and(|x| self.has_target(x, true));
        let mut path = guard.map(<[TypedExpr]>::to_vec);
        let not_null = if let Some(op) = operand {
            let any_branch = self.branches_have(branches, else_has);
            if any_branch {
                self.with_pull_all().pull(op, pulled, guard, ok);
            } else {
                self.pull(op, pulled, guard, ok);
            }
            pull_volatile_guard(op, any_branch, self.width, pulled, guard, ok);
            let nn = guard_condition(op)
                .map(|x| TypedExpr::Not(Box::new(TypedExpr::IsNull(Box::new(x)))));
            Some((op.clone(), nn))
        } else {
            None
        };
        for idx in 0..branches.len() {
            let later = self.has_target(&branches[idx].1, true)
                || self.branches_have(&branches[idx + 1..], else_has);
            let compared = not_null
                .as_ref()
                .map(|(_, nn)| extend(path.as_deref(), nn.clone()));
            let when_guard = match &compared {
                Some(c) => c.as_deref(),
                None => path.as_deref(),
            };
            if later {
                self.with_pull_all()
                    .pull(&mut branches[idx].0, pulled, when_guard, ok);
            } else {
                self.pull(&mut branches[idx].0, pulled, when_guard, ok);
            }
            pull_volatile_guard(
                &mut branches[idx].0,
                later,
                self.width,
                pulled,
                when_guard,
                ok,
            );
            let cond = match &not_null {
                Some((op, _)) => TypedExpr::Cmp {
                    op: rizzdb_core::ast::CmpOp::Eq,
                    lhs: Box::new(op.clone()),
                    rhs: Box::new(branches[idx].0.clone()),
                },
                None => branches[idx].0.clone(),
            };
            let then = extend(path.as_deref(), guard_condition(&cond));
            self.pull(&mut branches[idx].1, pulled, then.as_deref(), ok);
            path = extend(path.as_deref(), taken_unless(&cond, true));
        }
        if let Some(x) = else_expr {
            self.pull(x, pulled, path.as_deref(), ok);
        }
    }
}

/// Replaces each correlated (or guarded/volatile uncorrelated) subquery in `e` by a read of the
/// column after the `FROM` columns and the ones pulled before it.
pub(crate) fn pull_correlated(
    e: &mut TypedExpr,
    width: usize,
    pulled: &mut Vec<(TypedExpr, DataType)>,
    ok: &mut bool,
) {
    PullMode {
        width,
        implicit_guard: false,
        pull_all: false,
    }
    .pull(e, pulled, Some(&[]), ok);
}

/// Like [`pull_correlated`], when an outer filter (`plain_on` in `CorrelatedLeftJoin`) already
/// short-circuits evaluation of `e`, so any top-level uncorrelated subquery inside `e` is also
/// pulled as a lazy `ApplyStep`.
pub(crate) fn pull_correlated_guarded(
    e: &mut TypedExpr,
    width: usize,
    pulled: &mut Vec<(TypedExpr, DataType)>,
    implicit_guard: bool,
    ok: &mut bool,
) {
    PullMode {
        width,
        implicit_guard,
        pull_all: false,
    }
    .pull(e, pulled, Some(&[]), ok);
}

/// Replaces every subquery in a DML row expression (`RowExprPlan`) with a synthetic slot while
/// preserving exact short-circuit guards (`CASE`/`AND`/`OR`/`COALESCE`) and hoisting volatile
/// guard expressions via the same single-authority extraction engine used by `SELECT`.
pub(crate) fn pull_all_guarded(
    e: &mut TypedExpr,
    width: usize,
    pulled: &mut Vec<(TypedExpr, DataType)>,
    ok: &mut bool,
) {
    PullMode {
        width,
        implicit_guard: false,
        pull_all: true,
    }
    .pull(e, pulled, Some(&[]), ok);
}

/// If `e` is volatile and reused in a downstream `Apply` guard (`needed`), pulls `e` once into
/// `pulled` (under `guard`) and replaces it with a column binding so both the outer expression and
/// downstream guards share a single evaluation.
fn pull_volatile_guard(
    e: &mut TypedExpr,
    needed: bool,
    width: usize,
    pulled: &mut Vec<(TypedExpr, DataType)>,
    guard: Option<&[TypedExpr]>,
    ok: &mut bool,
) {
    if !*ok || !needed || !e.is_volatile() {
        return;
    }
    let (Some(data_type), Some(guard)) = (e.data_type(), guard) else {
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
    let expr = std::mem::replace(e, column);
    let value = match guard
        .iter()
        .cloned()
        .reduce(|x, y| TypedExpr::And(Box::new(x), Box::new(y)))
    {
        None => expr,
        Some(g) => TypedExpr::Case {
            operand: None,
            branches: vec![(g, expr)],
            else_expr: None,
            ty: ExprType::Known(data_type),
        },
    };
    pulled.push((value, data_type));
}

/// `guard` and `cond`, or `None` when either is not a guard.
fn extend(guard: Option<&[TypedExpr]>, cond: Option<TypedExpr>) -> Option<Vec<TypedExpr>> {
    let mut g = guard?.to_vec();
    g.push(cond?);
    Some(g)
}

/// `cond` as a guard: `None` when it holds a subquery or is volatile. A subquery or volatile guard
/// expression pulled before is a column by now, which the apply computes before the subqueries
/// after it.
pub(crate) fn guard_condition(cond: &TypedExpr) -> Option<TypedExpr> {
    let mut sub = false;
    crate::select::walk(cond, |n| sub |= subquery_of(n).is_some());
    (!sub && !cond.is_volatile()).then(|| cond.clone())
}

/// True where `a` is not `value` (true where it is `NULL`): the condition under which `AND`
/// (`value` false) or `OR` (`value` true) evaluates its right operand.
fn taken_unless(a: &TypedExpr, value: bool) -> Option<TypedExpr> {
    let a = guard_condition(a)?;
    let not_value = if value {
        TypedExpr::Not(Box::new(a.clone()))
    } else {
        a.clone()
    };
    Some(TypedExpr::Or(
        Box::new(not_value),
        Box::new(TypedExpr::IsNull(Box::new(a))),
    ))
}

/// The type of a correlated subquery's value; `None` for one the apply does not run.
pub(crate) fn correlated_type(e: &TypedExpr) -> Option<DataType> {
    match e {
        TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::RowInSubquery { .. } => Some(DataType::Bool),
        TypedExpr::ArraySubquery { ty, .. } => Some(*ty),
        TypedExpr::ScalarSubquery { subquery, ty } => match ty {
            ExprType::Known(dt) => Some(*dt),
            _ => subquery.projections.first().map(|p| p.data_type),
        },
        _ => None,
    }
}
