//! Shared `ORDER BY` / `DISTINCT ON` target resolution and PostgreSQL `SELECT DISTINCT ON`
//! prefix-permutation validation.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::ast::Order;
use rizzdb_core::{DataType, Error, QueryErrorKind, Result};

use super::*;

fn col_binding_eq(a: ColumnBinding, b: ColumnBinding, scope_map: &[(ScopeId, ScopeId)]) -> bool {
    if a.slot != b.slot || a.depth != b.depth || a.data_type != b.data_type {
        return false;
    }
    if let Some(&(_, mapped_b)) = scope_map.iter().rev().find(|&&(sa, _)| sa == a.scope) {
        return b.scope == mapped_b;
    }
    if scope_map.iter().any(|&(_, sb)| sb == b.scope) {
        return false;
    }
    a.scope == b.scope
}

fn scope_entry_eq(a: &ScopeEntry, b: &ScopeEntry, scope_map: &[(ScopeId, ScopeId)]) -> bool {
    a.schema == b.schema
        && a.qualifier == b.qualifier
        && a.name == b.name
        && col_binding_eq(a.binding, b.binding, scope_map)
        // scope: structural alpha-equivalence across subquery BindScopes
        && a.natural_shadow == b.natural_shadow
        && a.coalesce_with.len() == b.coalesce_with.len()
        && a.coalesce_with
            .iter()
            .zip(&b.coalesce_with)
            .all(|(x, y)| col_binding_eq(*x, *y, scope_map))
        && a.origin == b.origin
        && a.coalesce_origins == b.coalesce_origins
}

// recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
fn expr_slice_eq(
    a: &[TypedExpr],
    b: &[TypedExpr],
    scope_map: &mut Vec<(ScopeId, ScopeId)>,
) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| expr_eq_inner(x, y, scope_map))
}

// recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
fn opt_expr_eq(
    a: Option<&TypedExpr>,
    b: Option<&TypedExpr>,
    scope_map: &mut Vec<(ScopeId, ScopeId)>,
) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => expr_eq_inner(x, y, scope_map),
        (None, None) => true,
        _ => false,
    }
}

// recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
fn window_order_eq(
    a: &[BoundWindowOrder],
    b: &[BoundWindowOrder],
    scope_map: &mut Vec<(ScopeId, ScopeId)>,
) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.order == y.order && expr_eq_inner(&x.expr, &y.expr, scope_map))
}

// recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
fn frame_bound_eq(
    a: &WindowFrameBound,
    b: &WindowFrameBound,
    scope_map: &mut Vec<(ScopeId, ScopeId)>,
) -> bool {
    match (a, b) {
        (WindowFrameBound::UnboundedPreceding, WindowFrameBound::UnboundedPreceding)
        | (WindowFrameBound::CurrentRow, WindowFrameBound::CurrentRow)
        | (WindowFrameBound::UnboundedFollowing, WindowFrameBound::UnboundedFollowing) => true,
        (WindowFrameBound::Preceding(x), WindowFrameBound::Preceding(y))
        | (WindowFrameBound::Following(x), WindowFrameBound::Following(y)) => {
            expr_eq_inner(x, y, scope_map)
        }
        _ => false,
    }
}

// recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
fn order_target_eq(
    a: &BoundOrderTarget,
    b: &BoundOrderTarget,
    scope_map: &mut Vec<(ScopeId, ScopeId)>,
) -> bool {
    match (a, b) {
        (BoundOrderTarget::OutputSlot(s1), BoundOrderTarget::OutputSlot(s2)) => s1 == s2,
        (BoundOrderTarget::Expr(e1), BoundOrderTarget::Expr(e2)) => {
            expr_eq_inner(e1, e2, scope_map)
        }
        _ => false,
    }
}

// recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
fn from_eq_inner(a: &BoundFrom, b: &BoundFrom, scope_map: &mut Vec<(ScopeId, ScopeId)>) -> bool {
    match (a, b) {
        (
            BoundFrom::Table {
                table_id: t1,
                def: d1,
                qualifier: q1,
                emit_row_id: e1,
            },
            BoundFrom::Table {
                table_id: t2,
                def: d2,
                qualifier: q2,
                emit_row_id: e2,
            },
        ) => t1 == t2 && d1 == d2 && q1 == q2 && e1 == e2,
        (
            BoundFrom::Subquery {
                query: s1,
                qualifier: q1,
                columns: c1,
            },
            BoundFrom::Subquery {
                query: s2,
                qualifier: q2,
                columns: c2,
            },
        ) => q1 == q2 && c1 == c2 && select_eq_inner(s1, s2, scope_map),
        (
            BoundFrom::CteRef {
                cte_name: n1,
                qualifier: q1,
                columns: c1,
            },
            BoundFrom::CteRef {
                cte_name: n2,
                qualifier: q2,
                columns: c2,
            },
        ) => n1 == n2 && q1 == q2 && c1 == c2,
        (
            BoundFrom::TableFunc {
                name: n1,
                args: a1,
                qualifier: q1,
                columns: c1,
                with_ordinality: o1,
            },
            BoundFrom::TableFunc {
                name: n2,
                args: a2,
                qualifier: q2,
                columns: c2,
                with_ordinality: o2,
            },
        ) => n1 == n2 && q1 == q2 && c1 == c2 && o1 == o2 && expr_slice_eq(a1, a2, scope_map),
        (
            BoundFrom::Virtual {
                name: n1,
                qualifier: q1,
                columns: c1,
            },
            BoundFrom::Virtual {
                name: n2,
                qualifier: q2,
                columns: c2,
            },
        ) => n1 == n2 && q1 == q2 && c1 == c2,
        _ => false,
    }
}

// recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
fn join_eq_inner(a: &BoundJoin, b: &BoundJoin, scope_map: &mut Vec<(ScopeId, ScopeId)>) -> bool {
    a.kind == b.kind
        // scope: structural alpha-equivalence across subquery BoundJoin metadata
        && a.natural == b.natural
        && a.using == b.using
        && a.lateral == b.lateral
        && from_eq_inner(&a.right, &b.right, scope_map)
        && opt_expr_eq(a.on.as_ref(), b.on.as_ref(), scope_map)
}

// recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
fn select_eq_inner(
    a: &BoundSelect,
    b: &BoundSelect,
    scope_map: &mut Vec<(ScopeId, ScopeId)>,
) -> bool {
    if a.distinct != b.distinct
        || a.limit != b.limit
        || a.offset != b.offset
        || a.fetch_with_ties != b.fetch_with_ties
        || a.locking != b.locking
        || a.output_schema != b.output_schema
        || a.wildcard != b.wildcard
        || a.ctes.len() != b.ctes.len()
        || a.joins.len() != b.joins.len()
        || a.projections.len() != b.projections.len()
        || a.distinct_on.len() != b.distinct_on.len()
        || a.order_by.len() != b.order_by.len()
        || a.unions.len() != b.unions.len()
        || a.outer_refs.len() != b.outer_refs.len()
        || a.input_scope.entries.len() != b.input_scope.entries.len()
    {
        return false;
    }
    let ctes_eq = a.ctes.iter().zip(&b.ctes).all(|(c1, c2)| {
        c1.name == c2.name
            && c1.recursive == c2.recursive
            && c1.union_all == c2.union_all
            && c1.materialized == c2.materialized
            && select_eq_inner(&c1.query, &c2.query, scope_map)
            && match (&c1.recursive_term, &c2.recursive_term) {
                (Some(r1), Some(r2)) => select_eq_inner(r1, r2, scope_map),
                (None, None) => true,
                _ => false,
            }
    });
    if !ctes_eq {
        return false;
    }
    scope_map.push((a.input_scope.scope_id, b.input_scope.scope_id));
    let body_eq = a
        .input_scope
        .entries
        .iter()
        .zip(&b.input_scope.entries)
        .all(|(e1, e2)| scope_entry_eq(e1, e2, scope_map))
        && a.outer_refs
            .iter()
            .zip(&b.outer_refs)
            .all(|(c1, c2)| col_binding_eq(*c1, *c2, scope_map))
        && match (&a.from, &b.from) {
            (Some(f1), Some(f2)) => from_eq_inner(f1, f2, scope_map),
            (None, None) => true,
            _ => false,
        }
        && a.joins
            .iter()
            .zip(&b.joins)
            .all(|(j1, j2)| join_eq_inner(j1, j2, scope_map))
        && opt_expr_eq(a.filter.as_ref(), b.filter.as_ref(), scope_map)
        && expr_slice_eq(&a.group_by, &b.group_by, scope_map)
        && opt_expr_eq(a.having.as_ref(), b.having.as_ref(), scope_map)
        && a.projections.iter().zip(&b.projections).all(|(p1, p2)| {
            p1.name == p2.name
                && p1.data_type == p2.data_type
                && expr_eq_inner(&p1.expr, &p2.expr, scope_map)
        })
        && a.distinct_on
            .iter()
            .zip(&b.distinct_on)
            .all(|(t1, t2)| order_target_eq(t1, t2, scope_map))
        && a.order_by.iter().zip(&b.order_by).all(|(o1, o2)| {
            o1.order == o2.order && order_target_eq(&o1.target, &o2.target, scope_map)
        })
        && opt_expr_eq(a.limit_expr.as_ref(), b.limit_expr.as_ref(), scope_map)
        && opt_expr_eq(a.offset_expr.as_ref(), b.offset_expr.as_ref(), scope_map)
        && a.unions.iter().zip(&b.unions).all(|(u1, u2)| {
            u1.op == u2.op && u1.all == u2.all && select_eq_inner(&u1.select, &u2.select, scope_map)
        });
    scope_map.pop();
    body_eq
}

// recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
fn expr_eq_compound(a: &TypedExpr, b: &TypedExpr, scope_map: &mut Vec<(ScopeId, ScopeId)>) -> bool {
    match (a, b) {
        (
            TypedExpr::Case {
                operand: o1,
                branches: b1,
                else_expr: e1,
                ty: t1,
            },
            TypedExpr::Case {
                operand: o2,
                branches: b2,
                else_expr: e2,
                ty: t2,
            },
        ) => {
            t1 == t2
                && b1.len() == b2.len()
                && opt_expr_eq(o1.as_deref(), o2.as_deref(), scope_map)
                && b1.iter().zip(b2).all(|((w1, th1), (w2, th2))| {
                    expr_eq_inner(w1, w2, scope_map) && expr_eq_inner(th1, th2, scope_map)
                })
                && opt_expr_eq(e1.as_deref(), e2.as_deref(), scope_map)
        }
        (
            TypedExpr::Agg {
                func: f1,
                arg: a1,
                delim: d1,
                filter: fl1,
                order_by: o1,
                ty: t1,
            },
            TypedExpr::Agg {
                func: f2,
                arg: a2,
                delim: d2,
                filter: fl2,
                order_by: o2,
                ty: t2,
            },
        ) => {
            f1 == f2
                && t1 == t2
                && opt_expr_eq(a1.as_deref(), a2.as_deref(), scope_map)
                && opt_expr_eq(d1.as_deref(), d2.as_deref(), scope_map)
                && opt_expr_eq(fl1.as_deref(), fl2.as_deref(), scope_map)
                && match (o1.as_deref(), o2.as_deref()) {
                    (Some(x), Some(y)) => window_order_eq(x, y, scope_map),
                    (None, None) => true,
                    _ => false,
                }
        }
        (
            TypedExpr::Window {
                func: f1,
                args: a1,
                filter: fl1,
                over: o1,
                ty: t1,
            },
            TypedExpr::Window {
                func: f2,
                args: a2,
                filter: fl2,
                over: o2,
                ty: t2,
            },
        ) => {
            f1 == f2
                && t1 == t2
                && expr_slice_eq(a1, a2, scope_map)
                && opt_expr_eq(fl1.as_deref(), fl2.as_deref(), scope_map)
                && expr_slice_eq(&o1.partition_by, &o2.partition_by, scope_map)
                && window_order_eq(&o1.order_by, &o2.order_by, scope_map)
                && match (&o1.frame, &o2.frame) {
                    (Some(fr1), Some(fr2)) => {
                        fr1.units == fr2.units
                            && frame_bound_eq(&fr1.start, &fr2.start, scope_map)
                            && frame_bound_eq(&fr1.end, &fr2.end, scope_map)
                    }
                    (None, None) => true,
                    _ => false,
                }
        }
        (
            TypedExpr::Exists {
                subquery: s1,
                negated: n1,
            },
            TypedExpr::Exists {
                subquery: s2,
                negated: n2,
            },
        ) => n1 == n2 && select_eq_inner(s1, s2, scope_map),
        (
            TypedExpr::InSubquery {
                expr: e1,
                subquery: s1,
                negated: n1,
            },
            TypedExpr::InSubquery {
                expr: e2,
                subquery: s2,
                negated: n2,
            },
        ) => n1 == n2 && expr_eq_inner(e1, e2, scope_map) && select_eq_inner(s1, s2, scope_map),
        (
            TypedExpr::ScalarSubquery {
                subquery: s1,
                ty: t1,
            },
            TypedExpr::ScalarSubquery {
                subquery: s2,
                ty: t2,
            },
        ) => t1 == t2 && select_eq_inner(s1, s2, scope_map),
        (
            TypedExpr::ArraySubquery {
                subquery: s1,
                ty: t1,
            },
            TypedExpr::ArraySubquery {
                subquery: s2,
                ty: t2,
            },
        ) => t1 == t2 && select_eq_inner(s1, s2, scope_map),
        (
            TypedExpr::RowCompare {
                op: o1,
                lhs: l1,
                rhs: r1,
            },
            TypedExpr::RowCompare {
                op: o2,
                lhs: l2,
                rhs: r2,
            },
        ) => o1 == o2 && expr_slice_eq(l1, l2, scope_map) && expr_slice_eq(r1, r2, scope_map),
        (
            TypedExpr::RowInList {
                lhs: l1,
                rows: r1,
                negated: n1,
            },
            TypedExpr::RowInList {
                lhs: l2,
                rows: r2,
                negated: n2,
            },
        ) => {
            n1 == n2
                && expr_slice_eq(l1, l2, scope_map)
                && r1.len() == r2.len()
                && r1
                    .iter()
                    .zip(r2)
                    .all(|(x, y)| expr_slice_eq(x, y, scope_map))
        }
        (
            TypedExpr::RowInSubquery {
                exprs: e1,
                subquery: s1,
                negated: n1,
            },
            TypedExpr::RowInSubquery {
                exprs: e2,
                subquery: s2,
                negated: n2,
            },
        ) => n1 == n2 && expr_slice_eq(e1, e2, scope_map) && select_eq_inner(s1, s2, scope_map),
        (
            TypedExpr::RowInSet {
                exprs: e1,
                values: v1,
                negated: n1,
            },
            TypedExpr::RowInSet {
                exprs: e2,
                values: v2,
                negated: n2,
            },
        ) => n1 == n2 && v1 == v2 && expr_slice_eq(e1, e2, scope_map),
        (TypedExpr::InitPlan { id: id1, ty: t1 }, TypedExpr::InitPlan { id: id2, ty: t2 }) => {
            id1 == id2 && t1 == t2
        }
        (
            TypedExpr::InitIn {
                id: id1,
                expr: e1,
                rhs_type: r1,
                negated: n1,
            },
            TypedExpr::InitIn {
                id: id2,
                expr: e2,
                rhs_type: r2,
                negated: n2,
            },
        ) => id1 == id2 && r1 == r2 && n1 == n2 && expr_eq_inner(e1, e2, scope_map),
        (
            TypedExpr::InitRowIn {
                id: id1,
                exprs: e1,
                negated: n1,
            },
            TypedExpr::InitRowIn {
                id: id2,
                exprs: e2,
                negated: n2,
            },
        ) => id1 == id2 && n1 == n2 && expr_slice_eq(e1, e2, scope_map),
        _ => false,
    }
}

// recursion-bounded: bound query/expr depth is bounded by parser Limit::TreeDepth / binder DepthBudget
fn expr_eq_inner(a: &TypedExpr, b: &TypedExpr, scope_map: &mut Vec<(ScopeId, ScopeId)>) -> bool {
    match (a, b) {
        (TypedExpr::Column(c1), TypedExpr::Column(c2)) => col_binding_eq(*c1, *c2, scope_map),
        (TypedExpr::UnresolvedColumn(c1), TypedExpr::UnresolvedColumn(c2)) => c1 == c2,
        (TypedExpr::Literal(v1, t1), TypedExpr::Literal(v2, t2)) => v1 == v2 && t1 == t2,
        (TypedExpr::Param { index: i1, ty: t1 }, TypedExpr::Param { index: i2, ty: t2 }) => {
            i1 == i2 && t1 == t2
        }
        (
            TypedExpr::Cast {
                expr: e1,
                target: t1,
            },
            TypedExpr::Cast {
                expr: e2,
                target: t2,
            },
        ) => t1 == t2 && expr_eq_inner(e1, e2, scope_map),
        (TypedExpr::Neg { expr: e1, ty: t1 }, TypedExpr::Neg { expr: e2, ty: t2 }) => {
            t1 == t2 && expr_eq_inner(e1, e2, scope_map)
        }
        (
            TypedExpr::BinOp {
                op: o1,
                lhs: l1,
                rhs: r1,
                ty: t1,
            },
            TypedExpr::BinOp {
                op: o2,
                lhs: l2,
                rhs: r2,
                ty: t2,
            },
        ) => {
            o1 == o2
                && t1 == t2
                && expr_eq_inner(l1, l2, scope_map)
                && expr_eq_inner(r1, r2, scope_map)
        }
        (
            TypedExpr::Cmp {
                op: o1,
                lhs: l1,
                rhs: r1,
            },
            TypedExpr::Cmp {
                op: o2,
                lhs: l2,
                rhs: r2,
            },
        ) => o1 == o2 && expr_eq_inner(l1, l2, scope_map) && expr_eq_inner(r1, r2, scope_map),
        (TypedExpr::And(l1, r1), TypedExpr::And(l2, r2))
        | (TypedExpr::Or(l1, r1), TypedExpr::Or(l2, r2)) => {
            expr_eq_inner(l1, l2, scope_map) && expr_eq_inner(r1, r2, scope_map)
        }
        (TypedExpr::Not(e1), TypedExpr::Not(e2))
        | (TypedExpr::IsNull(e1), TypedExpr::IsNull(e2)) => expr_eq_inner(e1, e2, scope_map),
        (
            TypedExpr::Like {
                expr: e1,
                pattern: p1,
                negated: n1,
            },
            TypedExpr::Like {
                expr: e2,
                pattern: p2,
                negated: n2,
            },
        ) => n1 == n2 && expr_eq_inner(e1, e2, scope_map) && expr_eq_inner(p1, p2, scope_map),
        (
            TypedExpr::InSet {
                expr: e1,
                values: v1,
                negated: n1,
            },
            TypedExpr::InSet {
                expr: e2,
                values: v2,
                negated: n2,
            },
        ) => n1 == n2 && v1 == v2 && expr_eq_inner(e1, e2, scope_map),
        (
            TypedExpr::Func {
                name: n1,
                args: a1,
                ty: t1,
            },
            TypedExpr::Func {
                name: n2,
                args: a2,
                ty: t2,
            },
        ) => n1 == n2 && t1 == t2 && expr_slice_eq(a1, a2, scope_map),
        _ => expr_eq_compound(a, b, scope_map),
    }
}

/// Structural equality between two bound expressions modulo freshly allocated `ScopeId`s inside
/// nested subqueries (alpha-equivalence).
pub(super) fn expr_eq_modulo_scope(a: &TypedExpr, b: &TypedExpr) -> bool {
    let mut scope_map = Vec::new();
    expr_eq_inner(a, b, &mut scope_map)
}

enum CanonicalTarget<'a> {
    Slot(SlotId),
    Expr(&'a TypedExpr),
}

fn canonicalize_target<'a>(
    t: &'a BoundOrderTarget,
    projections: &[BoundProjection],
) -> CanonicalTarget<'a> {
    match t {
        BoundOrderTarget::OutputSlot(s) => CanonicalTarget::Slot(*s),
        BoundOrderTarget::Expr(e) => {
            match projections
                .iter()
                .position(|p| expr_eq_modulo_scope(&p.expr, e))
            {
                Some(idx) => CanonicalTarget::Slot(SlotId(idx)),
                None => CanonicalTarget::Expr(e),
            }
        }
    }
}

/// Canonical equality between two bound sort / `DISTINCT ON` targets following PostgreSQL
/// `tleSortGroupRef` identity: explicit `OutputSlot`s must refer to the same slot, while
/// `Expr(e)` canonicalizes to the first matching projection slot (alpha-equivalent modulo nested
/// subquery `ScopeId`s).
pub(super) fn targets_match(
    a: &BoundOrderTarget,
    b: &BoundOrderTarget,
    projections: &[BoundProjection],
) -> bool {
    match (
        canonicalize_target(a, projections),
        canonicalize_target(b, projections),
    ) {
        (CanonicalTarget::Slot(s1), CanonicalTarget::Slot(s2)) => s1 == s2,
        (CanonicalTarget::Expr(e1), CanonicalTarget::Expr(e2)) => expr_eq_modulo_scope(e1, e2),
        _ => false,
    }
}

impl<'a, C: CatalogLookup> SqlBinder<'a, C> {
    pub(super) fn resolve_ordinal_target(
        &self,
        ord: usize,
        clause: &str,
        proj_len: usize,
    ) -> Result<BoundOrderTarget> {
        if ord == 0 || ord > proj_len {
            if self.mode == BindMode::Strict {
                return Err(Error::query_error(
                    QueryErrorKind::InvalidColumnReference,
                    format!("{clause} position {ord} is not in select list"),
                ));
            }
            return Ok(BoundOrderTarget::OutputSlot(SlotId(0)));
        }
        Ok(BoundOrderTarget::OutputSlot(SlotId(ord - 1)))
    }

    pub(super) fn resolve_sort_col_target(
        &mut self,
        col: &ColRef,
        projections: &[BoundProjection],
        clause: &str,
        params: &mut [Option<DataType>],
    ) -> Result<BoundOrderTarget> {
        let alias_hits = order_output_hits(col, projections.iter().map(|p| p.name.as_str()));
        if let [pos, rest @ ..] = alias_hits.as_slice() {
            if self.mode == BindMode::Strict
                && rest
                    .iter()
                    .any(|&i| !expr_eq_modulo_scope(&projections[i].expr, &projections[*pos].expr))
            {
                return Err(Error::query_error(
                    QueryErrorKind::AmbiguousColumn,
                    format!("ambiguous {clause} column {:?}", col.column),
                ));
            }
            return Ok(BoundOrderTarget::OutputSlot(SlotId(*pos)));
        }
        match self.resolve_col_expr(col) {
            Ok(Some(e)) => Ok(BoundOrderTarget::Expr(e)),
            Ok(None)
            | Err(
                Error::UnknownColumnName { .. }
                | Error::InvalidQuery {
                    kind: QueryErrorKind::UndefinedTable,
                    ..
                },
            ) if let Some(call) = self.json_dot_path(col)? => {
                Ok(BoundOrderTarget::Expr(self.bind_expr_inner(&call, params)?))
            }
            Ok(None)
            | Err(
                Error::UnknownColumnName { .. }
                | Error::InvalidQuery {
                    kind: QueryErrorKind::UndefinedTable,
                    ..
                },
            ) => {
                if self.mode == BindMode::Permissive {
                    Ok(BoundOrderTarget::Expr(TypedExpr::UnresolvedColumn(
                        col.clone(),
                    )))
                } else {
                    Err(self.unresolved_col_err(col))
                }
            }
            Err(e) => Err(e),
        }
    }

    pub(super) fn bind_order_item_target(
        &mut self,
        target: &OrderTarget,
        projections: &[BoundProjection],
        params: &mut [Option<DataType>],
    ) -> Result<BoundOrderTarget> {
        match target {
            OrderTarget::Ordinal(ord) => {
                self.resolve_ordinal_target(*ord, "ORDER BY", projections.len())
            }
            OrderTarget::Col(col) => {
                self.resolve_sort_col_target(col, projections, "ORDER BY", params)
            }
            OrderTarget::Agg { func, col } => {
                let mut arg_expr = col
                    .as_ref()
                    .map(|c| self.bind_expr_inner(&SqlExpr::Column(c.clone()), params))
                    .transpose()?;
                self.validate_agg_operand(*func, arg_expr.as_mut(), params)?;
                let out_ty = agg_output_type(
                    *func,
                    arg_expr.as_ref().and_then(TypedExpr::describe_data_type),
                );
                Ok(BoundOrderTarget::Expr(TypedExpr::Agg {
                    func: *func,
                    arg: arg_expr.map(Box::new),
                    delim: None,
                    filter: None,
                    order_by: None,
                    ty: out_ty,
                }))
            }
            OrderTarget::Expr(e) => Ok(BoundOrderTarget::Expr(self.bind_expr_inner(e, params)?)),
        }
    }

    #[inline(never)]
    pub(super) fn bind_distinct_on(
        &mut self,
        raw_keys: &[SqlExpr],
        projections: &[BoundProjection],
        order_by: &mut Vec<BoundOrderItem>,
        params: &mut [Option<DataType>],
    ) -> Result<Vec<BoundOrderTarget>> {
        if raw_keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut bound_keys = Vec::with_capacity(raw_keys.len());
        for key in raw_keys {
            let target = match key {
                SqlExpr::Literal(v) => {
                    if let Some(n) = v.as_i64() {
                        if n < 1 {
                            if self.mode == BindMode::Strict {
                                return Err(Error::query_error(
                                    QueryErrorKind::InvalidColumnReference,
                                    format!("DISTINCT ON position {n} is not in select list"),
                                ));
                            }
                            BoundOrderTarget::OutputSlot(SlotId(0))
                        } else {
                            let ord = usize::try_from(n).unwrap_or(usize::MAX);
                            self.resolve_ordinal_target(ord, "DISTINCT ON", projections.len())?
                        }
                    } else {
                        return Err(Error::query_error(
                            QueryErrorKind::Syntax,
                            "non-integer constant in DISTINCT ON",
                        ));
                    }
                }
                SqlExpr::Neg(inner) if matches!(inner.as_ref(), SqlExpr::Literal(v) if v.as_i64().is_some()) =>
                {
                    let SqlExpr::Literal(v) = inner.as_ref() else {
                        unreachable!();
                    };
                    let n = v.as_i64().expect("checked").saturating_neg();
                    if self.mode == BindMode::Strict {
                        return Err(Error::query_error(
                            QueryErrorKind::InvalidColumnReference,
                            format!("DISTINCT ON position {n} is not in select list"),
                        ));
                    }
                    BoundOrderTarget::OutputSlot(SlotId(0))
                }
                SqlExpr::Column(col) => {
                    self.resolve_sort_col_target(col, projections, "DISTINCT ON", params)?
                }
                other => BoundOrderTarget::Expr(self.bind_expr_inner(other, params)?),
            };
            if self.mode == BindMode::Strict {
                let dt = match &target {
                    BoundOrderTarget::OutputSlot(s) => projections.get(s.0).map(|p| p.data_type),
                    BoundOrderTarget::Expr(e) => e.describe_data_type(),
                };
                if let Some(dt) = dt
                    && !dt.is_orderable()
                {
                    return Err(invalid(format!(
                        "DISTINCT ON on non-orderable type {}",
                        dt.pg_type_name()
                    )));
                }
            }
            bound_keys.push(target);
        }

        // PostgreSQL `transformDistinctOnClause` prefix validation (with ORDER BY dedup first):
        // every DISTINCT ON expression must match the leading prefix of ORDER BY in any
        // permutation; strict-prefix ORDER BY appends remaining DISTINCT ON keys ASC NULLS LAST.
        let mut matched: Vec<BoundOrderTarget> = Vec::with_capacity(bound_keys.len());
        let mut seen_order: Vec<&BoundOrderTarget> = Vec::with_capacity(order_by.len());
        let mut skipped_sort = false;
        for item in order_by.iter() {
            if seen_order
                .iter()
                .any(|prev| targets_match(prev, &item.target, projections))
            {
                continue;
            }
            seen_order.push(&item.target);
            if bound_keys
                .iter()
                .any(|k| targets_match(k, &item.target, projections))
            {
                if skipped_sort && self.mode == BindMode::Strict {
                    return Err(Error::query_error(
                        QueryErrorKind::InvalidColumnReference,
                        "SELECT DISTINCT ON expressions must match initial ORDER BY expressions",
                    ));
                }
                matched.push(item.target.clone());
            } else {
                skipped_sort = true;
            }
        }
        for k in &bound_keys {
            if matched.iter().any(|m| targets_match(m, k, projections)) {
                continue;
            }
            if skipped_sort && self.mode == BindMode::Strict {
                return Err(Error::query_error(
                    QueryErrorKind::InvalidColumnReference,
                    "SELECT DISTINCT ON expressions must match initial ORDER BY expressions",
                ));
            }
            matched.push(k.clone());
            order_by.push(BoundOrderItem {
                target: k.clone(),
                order: Order::AscNullsLast,
            });
        }
        Ok(matched)
    }
}
