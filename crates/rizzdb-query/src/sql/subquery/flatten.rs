//! Flattening of a simple derived table or single-use `WITH` item into its outer statement, as
//! a rewrite of the bound statement (ADR-0074).
//!
//! The outer statement's columns of the derived table are replaced by the inner items' bound
//! expressions, the inner filter is conjoined with the outer one, and the inner `FROM` and scope
//! are taken over. The outer filter then reaches the base table's keys and indexes, and no
//! table is materialized.

use rizzdb_sql::{
    BoundFrom, BoundOrderItem, BoundOrderTarget, BoundProjection, BoundSelect, Limit, ScopeId,
    TypedExpr,
};

/// `b` with its one derived table or `WITH` item merged into it, when that keeps its meaning:
/// the inner statement reads nothing from an outer query, has a `FROM`, and does not group,
/// aggregate, deduplicate, order or cut its rows; the outer statement has no join, `UNION`,
/// subquery or full-text predicate. `None` leaves the relation to materialization.
pub(super) fn flatten_derived(b: &BoundSelect) -> Option<BoundSelect> {
    let (inner, ctes) = match b.from.as_ref()? {
        BoundFrom::Subquery { query, .. } => (query.as_ref(), b.ctes.as_slice()),
        BoundFrom::CteRef { cte_name, .. } => match b.ctes.as_slice() {
            [(name, query)] if name == cte_name => (query, &[][..]),
            _ => return None,
        },
        _ => return None,
    };
    if !b.joins.is_empty()
        || !b.unions.is_empty()
        || b.limit_expr.is_some()
        || b.offset_expr.is_some()
        || has_subquery(b)
        || super::super::fts_pushdown::bound_has_fts(b)
    {
        return None;
    }
    if inner.from.is_none()
        || !inner.ctes.is_empty()
        || !inner.unions.is_empty()
        || !inner.outer_refs.is_empty()
        || !inner.group_by.is_empty()
        || inner.having.is_some()
        || inner.distinct
        || !inner.order_by.is_empty()
        || inner.limit.is_some()
        || inner.offset.is_some()
        || inner.limit_expr.is_some()
        || inner.offset_expr.is_some()
        || inner.projections.len() != b.input_scope.entries.len()
        || inner
            .projections
            .iter()
            .any(|p| has_agg(&p.expr) || p.expr.data_type() != Some(p.data_type))
        || has_subquery(inner)
        || super::super::fts_pushdown::bound_has_fts(inner)
    {
        return None;
    }
    let scope = b.input_scope.scope_id;
    let items = inner.projections.as_slice();
    if !substitution_is_bounded(b, scope, items) {
        return None;
    }
    let sub = |e: &TypedExpr| {
        let mut e = e.clone();
        substitute(&mut e, scope, items);
        e
    };
    let filter = match (&inner.filter, &b.filter) {
        (Some(a), Some(c)) => Some(TypedExpr::And(Box::new(a.clone()), Box::new(sub(c)))),
        (Some(a), None) => Some(a.clone()),
        (None, c) => c.as_ref().map(sub),
    };
    Some(BoundSelect {
        input_scope: inner.input_scope.clone(),
        ctes: ctes.to_vec(),
        distinct: b.distinct,
        from: inner.from.clone(),
        joins: inner.joins.clone(),
        filter,
        group_by: b.group_by.iter().map(sub).collect(),
        having: b.having.as_ref().map(sub),
        projections: b
            .projections
            .iter()
            .map(|p| BoundProjection {
                name: p.name.clone(),
                expr: sub(&p.expr),
                data_type: p.data_type,
            })
            .collect(),
        order_by: b
            .order_by
            .iter()
            .map(|o| BoundOrderItem {
                target: match &o.target {
                    BoundOrderTarget::Expr(e) => BoundOrderTarget::Expr(sub(e)),
                    t => t.clone(),
                },
                order: o.order,
            })
            .collect(),
        limit: b.limit,
        offset: b.offset,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
        output_schema: b.output_schema.clone(),
        outer_refs: b.outer_refs.clone(),
        wildcard: b.wildcard,
        original: None,
    })
}

/// Extra expression nodes one flattening may add by repeating an inner item in several outer
/// references. Bounding the growth per step keeps a chain of nested derived tables linear in
/// its text instead of doubling per level (`SELECT x + x AS x FROM (SELECT x + x AS x ...)`).
const MAX_ADDED_NODES: usize = 64;

/// Nodes and height of an expression tree.
#[derive(Clone, Copy)]
struct Size {
    nodes: usize,
    height: usize,
}

/// The size of `e` once each column of `scope` (at depth 0) is replaced by its item, whose
/// sizes are `items`; `items` empty measures `e` as it is.
fn measure(e: &TypedExpr, scope: ScopeId, items: &[Size]) -> Size {
    if let TypedExpr::Column(c) = e
        && c.depth == 0
        && c.scope == scope
        && let Some(s) = items.get(c.slot.0)
    {
        return *s;
    }
    let mut size = Size {
        nodes: 1,
        height: 1,
    };
    e.for_each_child(|c| {
        let s = measure(c, scope, items);
        size.nodes = size.nodes.saturating_add(s.nodes);
        size.height = size.height.max(s.height + 1);
    });
    size
}

/// Whether substituting `items` into `b`'s clauses keeps every expression within
/// [`Limit::TreeDepth`] and adds at most [`MAX_ADDED_NODES`] nodes over the outer clauses and
/// the items taken together (ADR-0066 bounds hold after the rewrite as before it).
fn substitution_is_bounded(b: &BoundSelect, scope: ScopeId, items: &[BoundProjection]) -> bool {
    let item_sizes: Vec<Size> = items.iter().map(|p| measure(&p.expr, scope, &[])).collect();
    let mut before = item_sizes
        .iter()
        .fold(0usize, |n, s| n.saturating_add(s.nodes));
    let mut after = 0usize;
    let mut fits = true;
    let mut visit = |e: &TypedExpr| {
        before = before.saturating_add(measure(e, scope, &[]).nodes);
        let s = measure(e, scope, &item_sizes);
        after = after.saturating_add(s.nodes);
        fits &= s.height <= Limit::TreeDepth.max();
    };
    b.filter.iter().for_each(&mut visit);
    b.group_by.iter().for_each(&mut visit);
    b.having.iter().for_each(&mut visit);
    b.projections.iter().for_each(|p| visit(&p.expr));
    b.order_by.iter().for_each(|o| {
        if let BoundOrderTarget::Expr(e) = &o.target {
            visit(e);
        }
    });
    fits && after <= before.saturating_add(MAX_ADDED_NODES)
}

/// Replaces each column of `scope` (at depth 0) in `e` by the expression of its item.
fn substitute(e: &mut TypedExpr, scope: ScopeId, items: &[BoundProjection]) {
    if let TypedExpr::Column(c) = e
        && c.depth == 0
        && c.scope == scope
    {
        *e = items[c.slot.0].expr.clone();
        return;
    }
    e.for_each_child_mut(|c| substitute(c, scope, items));
}

fn any_expr(e: &TypedExpr, pred: &dyn Fn(&TypedExpr) -> bool) -> bool {
    if pred(e) {
        return true;
    }
    let mut found = false;
    e.for_each_child(|c| found = found || any_expr(c, pred));
    found
}

fn has_agg(e: &TypedExpr) -> bool {
    any_expr(e, &|e| matches!(e, TypedExpr::Agg { .. }))
}

/// Whether any clause of `b`, its join conditions included, holds a subquery.
fn has_subquery(b: &BoundSelect) -> bool {
    let sub = |e: &TypedExpr| {
        matches!(
            e,
            TypedExpr::Exists { .. }
                | TypedExpr::InSubquery { .. }
                | TypedExpr::ScalarSubquery { .. }
                | TypedExpr::ArraySubquery { .. }
        )
    };
    b.joins
        .iter()
        .filter_map(|j| j.on.as_ref())
        .chain(b.filter.iter())
        .chain(&b.group_by)
        .chain(b.having.iter())
        .chain(b.projections.iter().map(|p| &p.expr))
        .chain(b.order_by.iter().filter_map(|o| match &o.target {
            BoundOrderTarget::Expr(e) => Some(e),
            BoundOrderTarget::OutputSlot(_) => None,
        }))
        .any(|e| any_expr(e, &sub))
}
