//! Correlated `[NOT] EXISTS` and `IN` conjuncts of a `WHERE` become semi- and anti-joins
//! (ADR-0079).
//!
//! The subquery becomes a derived table of its `FROM` columns (and, for `IN`, its output) through
//! the conjuncts that read no outer row; the conjuncts that read outer columns become the join's
//! `ON`. A subquery that groups, aggregates, limits, or reads outer rows anywhere else stays as it
//! is.

use rizzdb_core::DataType;
use rizzdb_core::ast::CmpOp;
use rizzdb_sql::{
    BoundFrom, BoundJoin, BoundProjection, BoundSelect, ColumnBinding, JoinKind, ScopeId, SlotId,
    TypeCoercer, TypedExpr,
};

/// Rewrites the correlated conjuncts of `s` and of every statement nested in it.
pub(crate) fn decorrelate(s: &mut BoundSelect) {
    let mut next = 0;
    rewrite(s, &mut next);
    if s.outer_refs.is_empty() {
        debug_assert!(
            s.verify_invariants().is_ok(),
            "decorrelate violated BoundSelect invariants: {:?}",
            s.verify_invariants()
        );
    }
}

fn rewrite(s: &mut BoundSelect, next: &mut usize) {
    if let Some(BoundFrom::Subquery { query, .. }) = &mut s.from {
        rewrite(query, next);
    }
    for j in &mut s.joins {
        if let BoundFrom::Subquery { query, .. } = &mut j.right {
            rewrite(query, next);
        }
    }
    for u in &mut s.unions {
        rewrite(&mut u.select, next);
    }
    crate::subquery::for_each_expr_mut(s, &mut |e| nested(e, next));
    let Some(filter) = s.filter.take() else {
        return;
    };
    let mut kept = Vec::new();
    let mut parts = Vec::new();
    conjuncts(filter, &mut parts);
    for c in parts {
        match semi_join(s, &c, *next) {
            Some(j)
                if crate::subquery::from_is_pure_infallible(&j.right)
                    && (kept.is_empty()
                        || (kept.iter().all(crate::subquery::expr_is_pure_infallible)
                            && j.on
                                .as_ref()
                                .is_none_or(crate::subquery::expr_is_pure_infallible))) =>
            {
                *next += 1;
                s.joins.push(j);
            }
            _ => kept.push(c),
        }
    }
    s.filter = rizzdb_sql::combine_typed_conjuncts(kept);
}

fn nested(e: &mut TypedExpr, next: &mut usize) {
    match e {
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::RowInSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => rewrite(subquery, next),
        _ => {}
    }
    e.for_each_child_mut(|c| nested(c, next));
}

pub(crate) fn conjuncts(e: TypedExpr, out: &mut Vec<TypedExpr>) {
    let mut stack = vec![e];
    while let Some(mut cur) = stack.pop() {
        if let TypedExpr::And(a, b) = &mut cur {
            let right = std::mem::replace(
                b.as_mut(),
                TypedExpr::Literal(rizzdb_core::Value::Null, rizzdb_sql::ExprType::Null),
            );
            let left = std::mem::replace(
                a.as_mut(),
                TypedExpr::Literal(rizzdb_core::Value::Null, rizzdb_sql::ExprType::Null),
            );
            stack.push(right);
            stack.push(left);
        } else {
            out.push(cur);
        }
    }
}

/// The types of the columns `f` adds to its statement's slots.
fn from_types(f: &BoundFrom) -> Option<Vec<DataType>> {
    match f {
        BoundFrom::Table {
            def, emit_row_id, ..
        } => {
            let mut tys: Vec<DataType> = def.live_columns().map(|(_, d)| d.data_type).collect();
            if *emit_row_id {
                tys.push(DataType::Int64);
            }
            Some(tys)
        }
        BoundFrom::Subquery { columns, .. } => Some(columns.iter().map(|c| c.1).collect()),
        BoundFrom::TableFunc { columns, .. } | BoundFrom::CteRef { columns, .. } => {
            Some(columns.iter().map(|c| c.1).collect())
        }
        _ => None,
    }
}

/// The types of `s`'s slots: its `FROM` item's and its joined items' (semi- and anti-joined
/// items add none).
pub(crate) fn slot_types(s: &BoundSelect) -> Option<Vec<DataType>> {
    let mut types = from_types(s.from.as_ref()?)?;
    for j in &s.joins {
        let t = from_types(&j.right)?;
        if !matches!(j.kind, JoinKind::Semi | JoinKind::Anti) {
            types.extend(t);
        }
    }
    Some(types)
}

/// The join that replaces conjunct `c` of `outer`, when `c` is a correlated `[NOT] EXISTS` or
/// `IN` the rewrite covers.
fn semi_join(outer: &BoundSelect, c: &TypedExpr, k: usize) -> Option<BoundJoin> {
    let (sub, kind, lhs_slice): (&BoundSelect, JoinKind, &[TypedExpr]) = match c {
        TypedExpr::Exists { subquery, negated } => (
            subquery,
            if *negated {
                JoinKind::Anti
            } else {
                JoinKind::Semi
            },
            &[],
        ),
        TypedExpr::Not(inner) => match &**inner {
            TypedExpr::Exists {
                subquery,
                negated: false,
            } => (subquery, JoinKind::Anti, &[]),
            _ => return None,
        },
        TypedExpr::InSubquery {
            expr,
            subquery,
            negated: false,
        } => (subquery, JoinKind::Semi, std::slice::from_ref(&**expr)),
        TypedExpr::RowInSubquery {
            exprs,
            subquery,
            negated: false,
        } => (subquery, JoinKind::Semi, exprs.as_slice()),
        _ => return None,
    };
    if sub.outer_refs.is_empty()
        || !sub.distinct_on.is_empty()
        || !sub.group_by.is_empty()
        || sub.having.is_some()
        || !sub.unions.is_empty()
        || !sub.ctes.is_empty()
        || sub.limit.is_some()
        || sub.offset.is_some()
        || sub.limit_expr.is_some()
        || sub.offset_expr.is_some()
        || sub.fetch_with_ties
        || !sub.locking.is_empty()
        || sub.is_volatile()
        || crate::aggregate::aggregates(sub)
        || crate::project_set::has_srfs(sub)
        || crate::window::has_windows(sub)
        || sub
            .joins
            .iter()
            .any(|j| j.lateral || j.on.as_ref().is_some_and(|e| escapes(e, 0)))
        || std::iter::once(sub.from.as_ref())
            .flatten()
            .chain(sub.joins.iter().map(|j| &j.right))
            .any(from_escapes)
    {
        return None;
    }
    let width = slot_types(outer)?.len();
    let types = slot_types(sub)?;
    // The subquery's slot `i` is the join's slot `width + i`; its outer slot `j`, slot `j`.
    let lift = |e: &TypedExpr| -> Option<TypedExpr> {
        let mut e = e.clone();
        let mut ok = true;
        lift_slots(&mut e, width, &mut ok);
        ok.then_some(e)
    };
    let mut inner = Vec::new();
    let mut on = Vec::new();
    if let Some(f) = &sub.filter {
        let mut parts = Vec::new();
        conjuncts(f.clone(), &mut parts);
        let mut saw_correlated = false;
        for p in parts {
            if !escapes(&p, 0) {
                if saw_correlated && !crate::subquery::expr_is_pure_infallible(&p) {
                    // Preserve left-to-right short-circuit order: fall back to `Apply` so join
                    // predicate pushdown cannot evaluate a fallible inner conjunct before an
                    // earlier correlated predicate.
                    return None;
                }
                inner.push(p);
            } else {
                saw_correlated = true;
                on.push(lift(&p)?);
            }
        }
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
    if !lhs_slice.is_empty() {
        if sub.projections.len() != lhs_slice.len() {
            return None;
        }
        for (lhs, out) in lhs_slice.iter().zip(&sub.projections) {
            if lhs.is_volatile()
                || out.expr.is_volatile()
                || !crate::subquery::expr_is_pure_infallible(&out.expr)
                || has_subquery(lhs)
                || escapes(&out.expr, 0)
                || escapes(lhs, 0)
            {
                return None;
            }
            let at = projections.len();
            projections.push(BoundProjection {
                name: format!("c{at}"),
                expr: out.expr.clone(),
                data_type: out.data_type,
            });
            on.push(TypeCoercer::coerce_expr(TypedExpr::Cmp {
                op: CmpOp::Eq,
                lhs: Box::new(lhs.clone()),
                rhs: Box::new(TypedExpr::Column(ColumnBinding {
                    scope: ScopeId(0),
                    slot: SlotId(width + at),
                    depth: 0,
                    data_type: out.data_type,
                })),
            }));
        }
    }
    let columns: Vec<(String, DataType)> = projections
        .iter()
        .map(|p| (p.name.clone(), p.data_type))
        .collect();
    let mut query = sub.clone();
    query.filter = rizzdb_sql::combine_typed_conjuncts(inner);
    query.projections = projections;
    query.order_by.clear();
    query.distinct = false;
    query.distinct_on.clear();
    query.fetch_with_ties = false;
    query.wildcard = false;
    query.output_schema = columns.clone();
    query.outer_refs.clear();
    Some(BoundJoin {
        kind,
        natural: false,
        using: Vec::new(),
        right: BoundFrom::Subquery {
            query: Box::new(query),
            qualifier: format!("\u{0}exists{k}"),
            columns,
        },
        on: rizzdb_sql::combine_typed_conjuncts(on),
        lateral: false,
    })
}

/// Maps a conjunct of the subquery to the join's slots; clears `ok` when it reads a row further
/// out than the statement's or holds a subquery.
fn lift_slots(e: &mut TypedExpr, width: usize, ok: &mut bool) {
    match e {
        TypedExpr::Column(b) => match b.depth {
            0 => b.slot = SlotId(width + b.slot.0),
            1 => b.depth = 0,
            _ => *ok = false,
        },
        TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::RowInSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => *ok = false,
        _ => {}
    }
    e.for_each_child_mut(|c| lift_slots(c, width, ok));
}

/// Whether `e`, at nesting `n` below the subquery, reads a row outside the subquery.
/// Whether a `FROM` item reads the outer row (a table function's argument, a derived table's
/// clause): it is then no input of its own for a join.
fn from_escapes(f: &BoundFrom) -> bool {
    match f {
        BoundFrom::TableFunc { args, .. } => args.iter().any(|a| escapes(a, 0)),
        BoundFrom::Subquery { query, .. } => select_escapes(query, 1),
        _ => false,
    }
}

pub(crate) fn has_subquery(e: &TypedExpr) -> bool {
    let mut out = false;
    crate::select::walk(e, |x| {
        out |= matches!(
            x,
            TypedExpr::Exists { .. }
                | TypedExpr::InSubquery { .. }
                | TypedExpr::RowInSubquery { .. }
                | TypedExpr::ScalarSubquery { .. }
                | TypedExpr::ArraySubquery { .. }
        );
    });
    out
}

pub(crate) fn escapes(e: &TypedExpr, n: u16) -> bool {
    let mut out = false;
    crate::select::walk(e, |x| match x {
        TypedExpr::Column(b) => out |= b.depth > n,
        TypedExpr::Exists { subquery, .. }
        | TypedExpr::InSubquery { subquery, .. }
        | TypedExpr::RowInSubquery { subquery, .. }
        | TypedExpr::ScalarSubquery { subquery, .. }
        | TypedExpr::ArraySubquery { subquery, .. } => out |= select_escapes(subquery, n + 1),
        _ => {}
    });
    out
}

fn select_escapes(s: &BoundSelect, n: u16) -> bool {
    let from = s.from.iter().chain(s.joins.iter().map(|j| &j.right));
    if from
        .into_iter()
        .any(|f| !matches!(f, BoundFrom::Table { .. }))
        || !s.unions.is_empty()
    {
        return true;
    }
    let mut s = s.clone();
    let mut out = false;
    crate::subquery::for_each_expr_mut(&mut s, &mut |e| out |= escapes(e, n));
    out
}
