//! Shared sound 3VL predicate implication and canonical expression equivalence for partial and
//! expression ordered indexes (`docs/internals/indexes-and-segments.md`).
//!
//! Consumed by both:
//! - the query planner (`rizzdb-exec::access::choose`, `join`) to decide when a query `WHERE`
//!   filter implies a partial index's predicate and when a query expression matches an expression
//!   index key, and
//! - `INSERT ... ON CONFLICT (...) [WHERE ...]` arbiter inference (`rizzdb-query::sql::dml`).
//!
//! **Soundness invariant (strong 3VL implication):** `implies(Q, P) == true` guarantees that for
//! every row where `Q` evaluates to `TRUE` (not `FALSE` and not `NULL`), `P` also evaluates to
//! `TRUE`. False negatives (conservatively returning `false`) are safe; false positives are
//! forbidden.

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::cmp::Ordering;

use rizzdb_core::ast::CmpOp;
use rizzdb_core::{ColumnId, DataType, IndexArithOp, IndexExpr, IndexKey, Value};

use crate::index_bind::try_lower_query_expr;
use crate::ir::TypedExpr;

/// Canonical structural equivalence of two [`IndexExpr`] trees, normalizing commutative
/// operators (`=`, `<>`, `+`, `*`, `AND`, `OR`), flipped comparisons (`5 < x` == `x > 5`), and
/// redundant double negation (`NOT (NOT x)` == `x`).
#[must_use]
// recursion-bounded: IndexExpr depth is capped at MAX_INDEX_EXPR_DEPTH (64) at bind/decode time.
pub fn index_expr_eq(a: &IndexExpr, b: &IndexExpr) -> bool {
    let a = strip_double_not(a);
    let b = strip_double_not(b);
    match (a, b) {
        (IndexExpr::Column(x), IndexExpr::Column(y)) => x == y,
        (IndexExpr::Literal(x), IndexExpr::Literal(y)) => literal_eq(x, y),
        (
            IndexExpr::Cast {
                expr: e1,
                target: t1,
            },
            IndexExpr::Cast {
                expr: e2,
                target: t2,
            },
        ) => t1 == t2 && index_expr_eq(e1, e2),
        (IndexExpr::Neg(x), IndexExpr::Neg(y))
        | (IndexExpr::Not(x), IndexExpr::Not(y))
        | (IndexExpr::IsNull(x), IndexExpr::IsNull(y)) => index_expr_eq(x, y),
        (
            IndexExpr::BinOp {
                op: op1,
                lhs: l1,
                rhs: r1,
                result_type: rt1,
            },
            IndexExpr::BinOp {
                op: op2,
                lhs: l2,
                rhs: r2,
                result_type: rt2,
            },
        ) => {
            if op1 != op2 || rt1 != rt2 {
                return false;
            }
            if index_expr_eq(l1, l2) && index_expr_eq(r1, r2) {
                return true;
            }
            matches!(op1, IndexArithOp::Add | IndexArithOp::Mul)
                && index_expr_eq(l1, r2)
                && index_expr_eq(r1, l2)
        }
        (
            IndexExpr::Cmp {
                op: op1,
                lhs: l1,
                rhs: r1,
            },
            IndexExpr::Cmp {
                op: op2,
                lhs: l2,
                rhs: r2,
            },
        ) => {
            (op1 == op2 && index_expr_eq(l1, l2) && index_expr_eq(r1, r2))
                || (op1.flipped() == *op2 && index_expr_eq(l1, r2) && index_expr_eq(r1, l2))
        }
        (IndexExpr::And(a1, b1), IndexExpr::And(a2, b2))
        | (IndexExpr::Or(a1, b1), IndexExpr::Or(a2, b2)) => {
            (index_expr_eq(a1, a2) && index_expr_eq(b1, b2))
                || (index_expr_eq(a1, b2) && index_expr_eq(b1, a2))
        }
        (
            IndexExpr::Like {
                expr: e1,
                pattern: p1,
                negated: n1,
            },
            IndexExpr::Like {
                expr: e2,
                pattern: p2,
                negated: n2,
            },
        ) => n1 == n2 && index_expr_eq(e1, e2) && index_expr_eq(p1, p2),
        (
            IndexExpr::InList {
                expr: e1,
                values: v1,
                negated: n1,
            },
            IndexExpr::InList {
                expr: e2,
                values: v2,
                negated: n2,
            },
        ) => {
            n1 == n2
                && index_expr_eq(e1, e2)
                && v1.len() == v2.len()
                && v1.iter().zip(v2).all(|(x, y)| literal_eq(x, y))
        }
        (
            IndexExpr::Case {
                operand: o1,
                branches: br1,
                else_expr: el1,
            },
            IndexExpr::Case {
                operand: o2,
                branches: br2,
                else_expr: el2,
            },
        ) => {
            option_expr_eq(o1.as_deref(), o2.as_deref())
                && option_expr_eq(el1.as_deref(), el2.as_deref())
                && br1.len() == br2.len()
                && br1
                    .iter()
                    .zip(br2)
                    .all(|((w1, t1), (w2, t2))| index_expr_eq(w1, w2) && index_expr_eq(t1, t2))
        }
        (
            IndexExpr::Func {
                op: op1,
                args: a1,
                result_type: rt1,
            },
            IndexExpr::Func {
                op: op2,
                args: a2,
                result_type: rt2,
            },
        ) => {
            op1 == op2
                && rt1 == rt2
                && a1.len() == a2.len()
                && a1.iter().zip(a2).all(|(x, y)| index_expr_eq(x, y))
        }
        _ => false,
    }
}

// recursion-bounded: delegates to index_expr_eq (IndexExpr depth <= MAX_INDEX_EXPR_DEPTH).
fn option_expr_eq(a: Option<&IndexExpr>, b: Option<&IndexExpr>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => index_expr_eq(x, y),
        _ => false,
    }
}

/// Exact same-type literal equality for structural [`IndexExpr`] matching.
fn literal_eq(a: &Value, b: &Value) -> bool {
    a.exact_literal_eq(b)
}

/// Exact cross-type literal comparison for top-level constant implication (`e op1 c1 => e op2 c2`)
/// where subject expression types are already proven equal via [`index_expr_eq`].
fn safe_cmp_literals(a: &Value, b: &Value) -> Option<Ordering> {
    a.safe_implication_cmp(b)
}

fn strip_double_not(mut e: &IndexExpr) -> &IndexExpr {
    while let IndexExpr::Not(inner) = e
        && let IndexExpr::Not(inner2) = inner.as_ref()
    {
        e = inner2.as_ref();
    }
    e
}

/// Canonical equivalence of two [`IndexKey`] elements (used by `ON CONFLICT` arbiter matching).
#[must_use]
pub fn index_key_eq(a: &IndexKey, b: &IndexKey) -> bool {
    match (a, b) {
        (IndexKey::Column(x), IndexKey::Column(y)) => x == y,
        (
            IndexKey::Expr {
                expr: e1,
                data_type: t1,
            },
            IndexKey::Expr {
                expr: e2,
                data_type: t2,
            },
        ) => t1 == t2 && index_expr_eq(e1, e2),
        _ => false,
    }
}

/// Returns `true` iff query expression `typed` (with depth-0 slots mapped via `slot_to_col`)
/// has output type `expected_type` and canonically matches expression-index key `idx_expr`
/// (`docs/internals/indexes-and-segments.md`).
#[must_use]
pub fn typed_expr_matches_index_expr(
    typed: &TypedExpr,
    idx_expr: &IndexExpr,
    expected_type: DataType,
    slot_to_col: &[ColumnId],
) -> bool {
    if typed.describe_data_type() != Some(expected_type) {
        return false;
    }
    let Some(lowered) = try_lower_query_expr(typed, slot_to_col) else {
        return false;
    };
    index_expr_eq(&lowered, idx_expr)
}

/// Returns `true` iff [`IndexExpr`] `query_pred` strongly implies `idx_pred` under 3VL
/// (`ON CONFLICT (...) WHERE query_pred` matching partial index `WHERE idx_pred`; `docs/internals/indexes-and-segments.md`).
#[must_use]
pub fn predicate_implies(query_pred: &IndexExpr, idx_pred: &IndexExpr) -> bool {
    let mut conjuncts = Vec::new();
    collect_index_conjuncts(query_pred, &mut conjuncts);
    conjuncts_imply(&conjuncts, &[], idx_pred)
}

/// Returns `true` iff the conjunction of query `WHERE` predicates `query_filters` (whose depth-0
/// slots map via `slot_to_col` into table [`ColumnId`]s) strongly implies partial-index predicate
/// `idx_pred` under 3VL (`docs/internals/indexes-and-segments.md`).
///
/// Also extracts `IS NOT NULL` facts from strict parameterized comparisons (such as `col = $1`
/// implying `col IS NOT NULL`) even when the RHS is a query parameter.
#[must_use]
pub fn typed_filter_implies(
    query_filters: &[TypedExpr],
    idx_pred: &IndexExpr,
    slot_to_col: &[ColumnId],
) -> bool {
    if query_filters.is_empty() {
        return false;
    }
    let mut lowered_atoms = Vec::new();
    let mut not_null_exprs = Vec::new();
    for f in query_filters {
        collect_typed_facts(f, slot_to_col, &mut lowered_atoms, &mut not_null_exprs);
    }
    let refs: Vec<&IndexExpr> = lowered_atoms.iter().collect();
    conjuncts_imply(&refs, &not_null_exprs, idx_pred)
}

// recursion-bounded: IndexExpr depth is capped at MAX_INDEX_EXPR_DEPTH (64).
fn collect_index_conjuncts<'a>(e: &'a IndexExpr, out: &mut Vec<&'a IndexExpr>) {
    match strip_double_not(e) {
        IndexExpr::And(a, b) => {
            collect_index_conjuncts(a, out);
            collect_index_conjuncts(b, out);
        }
        other => out.push(other),
    }
}

// recursion-bounded: TypedExpr depth is capped at MAX_EXPR_DEPTH (64) at parse time.
fn collect_typed_facts(
    e: &TypedExpr,
    slot_to_col: &[ColumnId],
    lowered_atoms: &mut Vec<IndexExpr>,
    not_null_exprs: &mut Vec<IndexExpr>,
) {
    match e {
        TypedExpr::And(a, b) => {
            collect_typed_facts(a, slot_to_col, lowered_atoms, not_null_exprs);
            collect_typed_facts(b, slot_to_col, lowered_atoms, not_null_exprs);
        }
        _ => {
            if let Some(ix) = try_lower_query_expr(e, slot_to_col) {
                lowered_atoms.push(ix);
                return;
            }
            // Even if the full atom cannot be lowered (e.g. `col = $1`), extract strict
            // `IS NOT NULL` implications on the non-parameter operand(s)!
            match e {
                TypedExpr::Cmp { lhs, rhs, .. } => {
                    if let Some(l) = try_lower_query_expr(lhs, slot_to_col) {
                        not_null_exprs.push(l);
                    }
                    if let Some(r) = try_lower_query_expr(rhs, slot_to_col) {
                        not_null_exprs.push(r);
                    }
                }
                TypedExpr::Like { expr, pattern, .. } => {
                    if let Some(s) = try_lower_query_expr(expr, slot_to_col) {
                        not_null_exprs.push(s);
                    }
                    if let Some(p) = try_lower_query_expr(pattern, slot_to_col) {
                        not_null_exprs.push(p);
                    }
                }
                TypedExpr::Func { name, args, .. }
                    if matches!(
                        name.as_str(),
                        "PG_BETWEEN" | "PG_BETWEEN_SYMMETRIC" | "PG_IN_LIST"
                    ) && args.len() >= 2 =>
                {
                    if let Some(s) = try_lower_query_expr(&args[0], slot_to_col) {
                        not_null_exprs.push(s);
                    }
                }
                _ => {}
            }
        }
    }
}

// recursion-bounded: structurally descends on IndexExpr (depth <= MAX_INDEX_EXPR_DEPTH).
fn conjuncts_imply(
    q_atoms: &[&IndexExpr],
    extra_not_null: &[IndexExpr],
    target: &IndexExpr,
) -> bool {
    let target = strip_double_not(target);
    // Target decomposition: Q => (P1 AND P2) iff Q => P1 && Q => P2.
    if let IndexExpr::And(p1, p2) = target {
        return conjuncts_imply(q_atoms, extra_not_null, p1)
            && conjuncts_imply(q_atoms, extra_not_null, p2);
    }
    // Literal TRUE is always implied.
    if matches!(target, IndexExpr::Literal(Value::Bool(true))) {
        return true;
    }
    // Direct OR decomposition on target: Q => (P1 OR P2) if Q => P1 or Q => P2.
    if let IndexExpr::Or(p1, p2) = target
        && (conjuncts_imply(q_atoms, extra_not_null, p1)
            || conjuncts_imply(q_atoms, extra_not_null, p2))
    {
        return true;
    }
    // Check extra strict non-null facts for `target` = `NOT (e IS NULL)`.
    if let Some(inner) = unwrap_is_not_null(target)
        && extra_not_null.iter().any(|nn| index_expr_eq(nn, inner))
    {
        return true;
    }
    // Any single query conjunct implying `target` suffices.
    for &qa in q_atoms {
        if atom_implies(qa, target) {
            return true;
        }
    }
    false
}

fn unwrap_is_not_null(e: &IndexExpr) -> Option<&IndexExpr> {
    match strip_double_not(e) {
        IndexExpr::Not(inner) => match strip_double_not(inner) {
            IndexExpr::IsNull(subj) => Some(subj),
            _ => None,
        },
        _ => None,
    }
}

/// Canonicalizes boolean shorthands (`x` / `x = true` / `x IS TRUE` -> `(x, true)`;
/// `NOT x` / `x = false` / `x IS FALSE` -> `(x, false)`).
fn as_bool_eq(e: &IndexExpr) -> Option<(&IndexExpr, bool)> {
    let e = strip_double_not(e);
    match e {
        IndexExpr::Cmp {
            op: CmpOp::Eq,
            lhs,
            rhs,
        } => match (lhs.as_ref(), rhs.as_ref()) {
            (other, IndexExpr::Literal(Value::Bool(b)))
            | (IndexExpr::Literal(Value::Bool(b)), other) => Some((other, *b)),
            _ => None,
        },
        IndexExpr::Func {
            op: rizzdb_core::BuiltinScalarOp::PgIsTrue,
            args,
            ..
        } if args.len() == 1 => Some((&args[0], true)),
        IndexExpr::Func {
            op: rizzdb_core::BuiltinScalarOp::PgIsFalse,
            args,
            ..
        } if args.len() == 1 => Some((&args[0], false)),
        IndexExpr::Not(inner) => {
            let inner = strip_double_not(inner);
            // Do not treat `NOT (x IS NULL)` or `NOT (a = b)` as bare bool shorthand.
            if matches!(
                inner,
                IndexExpr::Column(_) | IndexExpr::Func { .. } | IndexExpr::Case { .. }
            ) {
                Some((inner, false))
            } else {
                None
            }
        }
        IndexExpr::Column(_) => Some((e, true)),
        _ => None,
    }
}

/// Extracts `(subject, op, non_null_literal)` from `lhs op rhs` (flipping if literal is on LHS).
fn as_expr_cmp_lit(e: &IndexExpr) -> Option<(&IndexExpr, CmpOp, &Value)> {
    let IndexExpr::Cmp { op, lhs, rhs } = strip_double_not(e) else {
        return None;
    };
    match (lhs.as_ref(), rhs.as_ref()) {
        (subj, IndexExpr::Literal(v)) if !matches!(v, Value::Null) => Some((subj, *op, v)),
        (IndexExpr::Literal(v), subj) if !matches!(v, Value::Null) => Some((subj, op.flipped(), v)),
        _ => None,
    }
}

/// Sound atomic 3VL implication: `qa => target`.
// recursion-bounded: Or/InList/PG_BETWEEN strictly reduce qa size (depth <= MAX_INDEX_EXPR_DEPTH).
fn atom_implies(qa: &IndexExpr, target: &IndexExpr) -> bool {
    let qa = strip_double_not(qa);
    let target = strip_double_not(target);

    // 1. Exact canonical equality.
    if index_expr_eq(qa, target) {
        return true;
    }

    // 2. LHS disjunction: `(Q1 OR Q2) => P` iff BOTH `Q1 => P` AND `Q2 => P`.
    if let IndexExpr::Or(q1, q2) = qa {
        let mut c1 = Vec::new();
        let mut c2 = Vec::new();
        collect_index_conjuncts(q1, &mut c1);
        collect_index_conjuncts(q2, &mut c2);
        return conjuncts_imply(&c1, &[], target) && conjuncts_imply(&c2, &[], target);
    }

    // 3. Boolean shorthand equivalence (`active` <=> `active = true` <=> `active IS TRUE`,
    //    `NOT active` <=> `active = false` <=> `active IS FALSE`).
    if let Some((q_subj, q_val)) = as_bool_eq(qa) {
        if let Some((t_subj, t_val)) = as_bool_eq(target)
            && q_val == t_val
            && index_expr_eq(q_subj, t_subj)
        {
            return true;
        }
        // `x = true` implies `x IS NOT NULL` and `x IS NOT FALSE`; `x = false` implies `x IS NOT NULL` and `x IS NOT TRUE`.
        if let Some(t_nn) = unwrap_is_not_null(target)
            && index_expr_eq(q_subj, t_nn)
        {
            return true;
        }
        if let IndexExpr::Func { op, args, .. } = target
            && args.len() == 1
            && index_expr_eq(q_subj, &args[0])
            && ((q_val && *op == rizzdb_core::BuiltinScalarOp::PgIsNotFalse)
                || (!q_val && *op == rizzdb_core::BuiltinScalarOp::PgIsNotTrue))
        {
            return true;
        }
    }

    // 4. `target` is `e IS NOT NULL`: implied by any strict predicate on `e`.
    if let Some(t_nn) = unwrap_is_not_null(target)
        && implies_not_null(qa, t_nn)
    {
        return true;
    }

    // 5. Scalar comparison range/equality implication: `e op1 c1 => e op2 c2`.
    if let Some((q_subj, q_op, q_lit)) = as_expr_cmp_lit(qa) {
        if let Some((t_subj, t_op, t_lit)) = as_expr_cmp_lit(target)
            && index_expr_eq(q_subj, t_subj)
            && let Some(ord) = safe_cmp_literals(q_lit, t_lit)
            && cmp_implies(q_op, t_op, ord)
        {
            return true;
        }
        // `e = c1` => `e IN (...)` / `e NOT IN (...)`.
        if q_op == CmpOp::Eq
            && let IndexExpr::InList {
                expr: t_subj,
                values: t_vals,
                negated,
            } = target
            && index_expr_eq(q_subj, t_subj)
        {
            if !*negated
                && t_vals
                    .iter()
                    .any(|v| safe_cmp_literals(q_lit, v) == Some(Ordering::Equal))
            {
                return true;
            }
            if *negated
                && t_vals.iter().all(|v| {
                    matches!(
                        safe_cmp_literals(q_lit, v),
                        Some(Ordering::Less | Ordering::Greater)
                    )
                })
            {
                return true;
            }
        }
        // `e = c1` => `e IS DISTINCT FROM c2` (when c1 != c2 or c2 IS NULL) or `e IS NOT DISTINCT FROM c1`.
        if q_op == CmpOp::Eq
            && let IndexExpr::Func { op, args, .. } = target
            && args.len() == 2
        {
            let matched = match (&args[0], &args[1]) {
                (s, IndexExpr::Literal(v)) | (IndexExpr::Literal(v), s)
                    if index_expr_eq(q_subj, s) =>
                {
                    Some(v)
                }
                _ => None,
            };
            if let Some(t_lit) = matched {
                if *op == rizzdb_core::BuiltinScalarOp::IsNotDistinctFrom
                    && safe_cmp_literals(q_lit, t_lit) == Some(Ordering::Equal)
                {
                    return true;
                }
                if *op == rizzdb_core::BuiltinScalarOp::IsDistinctFrom
                    && (matches!(t_lit, Value::Null)
                        || matches!(
                            safe_cmp_literals(q_lit, t_lit),
                            Some(Ordering::Less | Ordering::Greater)
                        ))
                {
                    return true;
                }
            }
        }
    }

    // 6. `e IN (v1, v2, ...)` (non-negated, non-empty, all non-NULL): implies `target` iff EVERY
    //    `e = vi` implies `target`! (Covers `IN => IN`, `IN => NOT IN`, `IN => range`, `IN => OR`!)
    if let IndexExpr::InList {
        expr: q_subj,
        values: q_vals,
        negated: false,
    } = qa
        && !q_vals.is_empty()
        && q_vals.iter().all(|v| !matches!(v, Value::Null))
    {
        let all_imply = q_vals.iter().all(|v| {
            let eq_atom = IndexExpr::Cmp {
                op: CmpOp::Eq,
                lhs: q_subj.clone(),
                rhs: Box::new(IndexExpr::Literal(v.clone())),
            };
            conjuncts_imply(&[&eq_atom], &[], target)
        });
        if all_imply {
            return true;
        }
    }

    // 7. `e BETWEEN lo AND hi` (constant non-NULL lo, hi): equivalent to `e >= lo AND e <= hi`.
    if let IndexExpr::Func {
        op: rizzdb_core::BuiltinScalarOp::PgBetween,
        args,
        ..
    } = qa
        && args.len() == 3
    {
        let ge = IndexExpr::Cmp {
            op: CmpOp::Ge,
            lhs: Box::new(args[0].clone()),
            rhs: Box::new(args[1].clone()),
        };
        let le = IndexExpr::Cmp {
            op: CmpOp::Le,
            lhs: Box::new(args[0].clone()),
            rhs: Box::new(args[2].clone()),
        };
        return conjuncts_imply(&[&ge, &le], &[], target);
    }

    false
}

/// Whether `qa` evaluating to `TRUE` guarantees `subj` is NOT NULL under 3VL.
fn implies_not_null(qa: &IndexExpr, subj: &IndexExpr) -> bool {
    match strip_double_not(qa) {
        IndexExpr::Cmp { lhs, rhs, .. } => index_expr_eq(lhs, subj) || index_expr_eq(rhs, subj),
        IndexExpr::Like { expr, pattern, .. } => {
            index_expr_eq(expr, subj) || index_expr_eq(pattern, subj)
        }
        IndexExpr::InList {
            expr,
            values,
            negated: false,
        } => !values.is_empty() && index_expr_eq(expr, subj),
        IndexExpr::InList {
            expr,
            values,
            negated: true,
        } => !values.is_empty() && index_expr_eq(expr, subj),
        IndexExpr::Func {
            op:
                rizzdb_core::BuiltinScalarOp::PgBetween
                | rizzdb_core::BuiltinScalarOp::PgBetweenSymmetric
                | rizzdb_core::BuiltinScalarOp::PgInList,
            args,
            ..
        } if args.len() >= 2 => index_expr_eq(&args[0], subj),
        IndexExpr::Func {
            op: rizzdb_core::BuiltinScalarOp::PgIsTrue | rizzdb_core::BuiltinScalarOp::PgIsFalse,
            args,
            ..
        } if args.len() == 1 => index_expr_eq(&args[0], subj),
        IndexExpr::Func {
            op: rizzdb_core::BuiltinScalarOp::IsDistinctFrom,
            args,
            ..
        } if args.len() == 2
            && ((matches!(args[1], IndexExpr::Literal(Value::Null))
                && index_expr_eq(&args[0], subj))
                || (matches!(args[0], IndexExpr::Literal(Value::Null))
                    && index_expr_eq(&args[1], subj))) =>
        {
            true
        }
        _ => false,
    }
}

/// Given `ord = c1.cmp(c2)`, returns `true` iff `(x q_op c1) => (x t_op c2)` for all non-NULL `x`.
const fn cmp_implies(q_op: CmpOp, t_op: CmpOp, ord: Ordering) -> bool {
    use CmpOp::{Eq, Ge, Gt, Le, Lt, Ne};
    use Ordering::{Equal, Greater, Less};
    match (q_op, t_op, ord) {
        // `x = c1` implies `x t_op c2` iff `c1 t_op c2`.
        (Eq, Eq, Equal)
        | (Eq, Ne, Less | Greater)
        | (Eq, Lt, Less)
        | (Eq, Le, Less | Equal)
        | (Eq, Gt, Greater)
        | (Eq, Ge, Greater | Equal) => true,
        // `x > c1`
        (Gt, Gt, Greater | Equal) | (Gt, Ge, Greater | Equal) | (Gt, Ne, Greater | Equal) => true,
        // `x >= c1`
        (Ge, Ge, Greater | Equal) | (Ge, Gt, Greater) | (Ge, Ne, Greater) => true,
        // `x < c1`
        (Lt, Lt, Less | Equal) | (Lt, Le, Less | Equal) | (Lt, Ne, Less | Equal) => true,
        // `x <= c1`
        (Le, Le, Less | Equal) | (Le, Lt, Less) | (Le, Ne, Less) => true,
        // `x <> c1` only implies `x <> c1`.
        (Ne, Ne, Equal) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::ast::CmpOp;

    fn col(i: u16) -> IndexExpr {
        IndexExpr::Column(ColumnId::new(i))
    }

    fn cmp(lhs: IndexExpr, op: CmpOp, rhs: IndexExpr) -> IndexExpr {
        IndexExpr::Cmp {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        }
    }

    fn is_not_null(e: IndexExpr) -> IndexExpr {
        IndexExpr::Not(Box::new(IndexExpr::IsNull(Box::new(e))))
    }

    #[test]
    fn sound_positive_and_negative_3vl_implications() {
        let a = col(0);
        let b = col(1);

        // Positive cases
        assert!(predicate_implies(
            &cmp(a.clone(), CmpOp::Gt, IndexExpr::Literal(Value::Int64(10))),
            &cmp(a.clone(), CmpOp::Gt, IndexExpr::Literal(Value::Int64(0))),
        ));
        assert!(predicate_implies(
            &cmp(a.clone(), CmpOp::Eq, IndexExpr::Literal(Value::Int64(5))),
            &is_not_null(a.clone()),
        ));
        assert!(predicate_implies(
            &cmp(a.clone(), CmpOp::Eq, IndexExpr::Literal(Value::Int64(5))),
            &cmp(a.clone(), CmpOp::Ne, IndexExpr::Literal(Value::Int64(0))),
        ));
        assert!(predicate_implies(
            &a,
            &cmp(a.clone(), CmpOp::Eq, IndexExpr::Literal(Value::Bool(true))),
        ));
        assert!(predicate_implies(
            &IndexExpr::And(
                Box::new(cmp(
                    a.clone(),
                    CmpOp::Eq,
                    IndexExpr::Literal(Value::Int64(1))
                )),
                Box::new(cmp(
                    b.clone(),
                    CmpOp::Eq,
                    IndexExpr::Literal(Value::Int64(2))
                )),
            ),
            &cmp(a.clone(), CmpOp::Eq, IndexExpr::Literal(Value::Int64(1))),
        ));
        assert!(predicate_implies(
            &IndexExpr::InList {
                expr: Box::new(a.clone()),
                values: vec![Value::Int64(5), Value::Int64(10)],
                negated: false,
            },
            &cmp(a.clone(), CmpOp::Gt, IndexExpr::Literal(Value::Int64(0))),
        ));
        assert!(predicate_implies(
            &IndexExpr::Or(
                Box::new(cmp(
                    a.clone(),
                    CmpOp::Eq,
                    IndexExpr::Literal(Value::Int64(5))
                )),
                Box::new(cmp(
                    a.clone(),
                    CmpOp::Gt,
                    IndexExpr::Literal(Value::Int64(10))
                )),
            ),
            &cmp(a.clone(), CmpOp::Gt, IndexExpr::Literal(Value::Int64(0))),
        ));

        // Negative cases (3VL soundness: MUST NOT false-positive!)
        assert!(!predicate_implies(
            &IndexExpr::IsNull(Box::new(a.clone())),
            &cmp(a.clone(), CmpOp::Ne, IndexExpr::Literal(Value::Int64(5))),
        ));
        assert!(!predicate_implies(
            &cmp(a.clone(), CmpOp::Gt, IndexExpr::Literal(Value::Int64(0))),
            &cmp(a.clone(), CmpOp::Gt, IndexExpr::Literal(Value::Int64(10))),
        ));
        assert!(!predicate_implies(
            &IndexExpr::Or(
                Box::new(cmp(
                    a.clone(),
                    CmpOp::Gt,
                    IndexExpr::Literal(Value::Int64(10))
                )),
                Box::new(cmp(
                    b.clone(),
                    CmpOp::Eq,
                    IndexExpr::Literal(Value::Int64(1))
                )),
            ),
            &cmp(a.clone(), CmpOp::Gt, IndexExpr::Literal(Value::Int64(0))),
        ));
        assert!(!predicate_implies(
            &IndexExpr::Func {
                op: rizzdb_core::BuiltinScalarOp::IsDistinctFrom,
                args: vec![a.clone(), IndexExpr::Literal(Value::Int64(5))],
                result_type: Some(rizzdb_core::DataType::Bool),
            },
            &cmp(a.clone(), CmpOp::Ne, IndexExpr::Literal(Value::Int64(5))),
        ));
        assert!(!predicate_implies(
            &is_not_null(a.clone()),
            &cmp(a, CmpOp::Eq, IndexExpr::Literal(Value::Int64(1))),
        ));
    }

    #[test]
    fn type_preserving_expr_eq_and_safe_literal_implication() {
        let a = col(0);
        let div_int = IndexExpr::BinOp {
            op: IndexArithOp::Div,
            lhs: Box::new(a.clone()),
            rhs: Box::new(IndexExpr::Literal(Value::Int32(2))),
            result_type: Some(DataType::Int32),
        };
        let div_dec = IndexExpr::BinOp {
            op: IndexArithOp::Div,
            lhs: Box::new(a.clone()),
            rhs: Box::new(IndexExpr::Literal(Value::decimal(20, 1).unwrap())),
            result_type: Some(DataType::Decimal {
                precision: 38,
                scale: 6,
            }),
        };
        // Integer division `(a / 2)` MUST NOT equal decimal division `(a / 2.0)`.
        assert!(!index_expr_eq(&div_int, &div_dec));
        assert!(!predicate_implies(
            &cmp(
                div_int.clone(),
                CmpOp::Eq,
                IndexExpr::Literal(Value::Int32(1))
            ),
            &cmp(
                div_dec.clone(),
                CmpOp::Eq,
                IndexExpr::Literal(Value::decimal(10, 1).unwrap())
            ),
        ));
        assert!(!predicate_implies(
            &cmp(div_dec, CmpOp::Gt, IndexExpr::Literal(Value::Int32(0))),
            &cmp(div_int, CmpOp::Gt, IndexExpr::Literal(Value::Int32(0))),
        ));

        // Decimal literals with different display scales MUST NOT structurally match (`s || 1.0` != `s || 1.00`),
        // while top-level comparison implication (`a = 2.0 => a = 2.00`) remains true via `safe_implication_cmp`.
        let dec_2_0 = IndexExpr::Literal(Value::decimal(20, 1).unwrap());
        let dec_2_00 = IndexExpr::Literal(Value::decimal(200, 2).unwrap());
        assert!(!index_expr_eq(&dec_2_0, &dec_2_00));
        let cat_1_0 = IndexExpr::Func {
            op: rizzdb_core::BuiltinScalarOp::ConcatOp,
            args: vec![col(1), IndexExpr::Literal(Value::decimal(10, 1).unwrap())],
            result_type: Some(DataType::Text),
        };
        let cat_1_00 = IndexExpr::Func {
            op: rizzdb_core::BuiltinScalarOp::ConcatOp,
            args: vec![col(1), IndexExpr::Literal(Value::decimal(100, 2).unwrap())],
            result_type: Some(DataType::Text),
        };
        assert!(!index_expr_eq(&cat_1_0, &cat_1_00));
        assert!(predicate_implies(
            &cmp(a.clone(), CmpOp::Eq, dec_2_0.clone()),
            &cmp(a.clone(), CmpOp::Eq, dec_2_00),
        ));
        // Cross-type literals inside expressions MUST NOT match (`Int32(2)` != `Int64(2)` != `Decimal(2.0)`).
        assert!(!index_expr_eq(
            &IndexExpr::Literal(Value::Int32(2)),
            &IndexExpr::Literal(Value::Int64(2)),
        ));
        assert!(!index_expr_eq(
            &IndexExpr::Literal(Value::Int64(2)),
            &dec_2_0,
        ));

        // Func result_type mismatch MUST NOT match.
        let f_i32 = IndexExpr::Func {
            op: rizzdb_core::BuiltinScalarOp::Coalesce,
            args: vec![a.clone()],
            result_type: Some(DataType::Int32),
        };
        let f_i64 = IndexExpr::Func {
            op: rizzdb_core::BuiltinScalarOp::Coalesce,
            args: vec![a.clone()],
            result_type: Some(DataType::Int64),
        };
        assert!(!index_expr_eq(&f_i32, &f_i64));

        // Incompatible types in NOT IN / IS_DISTINCT_FROM MUST NOT produce false positives.
        assert!(!predicate_implies(
            &cmp(a.clone(), CmpOp::Eq, IndexExpr::Literal(Value::Int64(5))),
            &IndexExpr::InList {
                expr: Box::new(a.clone()),
                values: vec![Value::text("hello")],
                negated: true,
            },
        ));
        assert!(!predicate_implies(
            &cmp(a.clone(), CmpOp::Eq, IndexExpr::Literal(Value::Int64(5))),
            &IndexExpr::Func {
                op: rizzdb_core::BuiltinScalarOp::IsDistinctFrom,
                args: vec![a.clone(), IndexExpr::Literal(Value::text("hello"))],
                result_type: Some(DataType::Bool),
            },
        ));
        // Cross-family numeric comparisons ({Int*}, {Decimal}, {Float*}) and f64-collapsing
        // (Decimal, Decimal) pairs around 2^53 MUST NOT imply.
        assert!(!predicate_implies(
            &cmp(
                a.clone(),
                CmpOp::Eq,
                IndexExpr::Literal(Value::decimal(9_007_199_254_740_993, 0).unwrap())
            ),
            &cmp(
                a.clone(),
                CmpOp::Eq,
                IndexExpr::Literal(Value::float(9_007_199_254_740_992.0))
            ),
        ));
        assert!(!predicate_implies(
            &IndexExpr::InList {
                expr: Box::new(a.clone()),
                values: vec![
                    Value::Int64(9_007_199_254_740_993),
                    Value::Int64(9_007_199_254_740_995),
                ],
                negated: false,
            },
            &cmp(
                a.clone(),
                CmpOp::Gt,
                IndexExpr::Literal(Value::float(9_007_199_254_740_992.0))
            ),
        ));
        assert!(!predicate_implies(
            &IndexExpr::InList {
                expr: Box::new(a.clone()),
                values: vec![
                    Value::Int64(9_007_199_254_740_990),
                    Value::Int64(9_007_199_254_740_992),
                ],
                negated: false,
            },
            &IndexExpr::InList {
                expr: Box::new(a.clone()),
                values: vec![Value::decimal(90_071_992_547_409_930, 1).unwrap()],
                negated: true,
            },
        ));
        assert!(!predicate_implies(
            &cmp(
                a.clone(),
                CmpOp::Eq,
                IndexExpr::Literal(Value::decimal(90_071_992_547_409_920, 1).unwrap())
            ),
            &cmp(
                a.clone(),
                CmpOp::Ne,
                IndexExpr::Literal(Value::decimal(90_071_992_547_409_930, 1).unwrap())
            ),
        ));
        // Same-family non-collapsing Decimal comparison still implies cleanly.
        assert!(predicate_implies(
            &cmp(
                a.clone(),
                CmpOp::Eq,
                IndexExpr::Literal(Value::decimal(100, 1).unwrap())
            ),
            &cmp(
                a,
                CmpOp::Gt,
                IndexExpr::Literal(Value::decimal(50, 1).unwrap())
            ),
        ));
    }

    #[test]
    fn array_safe_implication_cmp_guards() {
        use rizzdb_core::{ArrayElemType, ArrayVal};

        let arr_val = |elem: ArrayElemType, vals: Vec<Value>| {
            IndexExpr::Literal(Value::Array(
                ArrayVal::from_values(elem, &[vals.len()], &[1], &vals).unwrap(),
            ))
        };
        let dec_elem = ArrayElemType::Decimal {
            precision: 38,
            scale: 1,
        };
        let f = col(0);

        // 1A: DOUBLE PRECISION[] with f64-collapsing Decimal[] literals around 2^53 MUST NOT imply.
        assert!(!predicate_implies(
            &cmp(
                f.clone(),
                CmpOp::Eq,
                arr_val(
                    dec_elem,
                    vec![Value::decimal(90_071_992_547_409_920, 1).unwrap()]
                ),
            ),
            &cmp(
                f.clone(),
                CmpOp::Ne,
                arr_val(
                    dec_elem,
                    vec![Value::decimal(90_071_992_547_409_930, 1).unwrap()]
                ),
            ),
        ));

        // 1B: Cross-family numeric arrays (Int64[] vs Float64[], Decimal[] vs Float64[]) MUST NOT imply.
        assert!(!predicate_implies(
            &cmp(
                f.clone(),
                CmpOp::Eq,
                arr_val(
                    ArrayElemType::Int64,
                    vec![Value::Int64(9_007_199_254_740_993)]
                ),
            ),
            &cmp(
                f.clone(),
                CmpOp::Gt,
                arr_val(
                    ArrayElemType::Float64,
                    vec![Value::float(9_007_199_254_740_992.0)]
                ),
            ),
        ));
        assert!(!predicate_implies(
            &cmp(
                f.clone(),
                CmpOp::Eq,
                arr_val(
                    dec_elem,
                    vec![Value::decimal(90_071_992_547_409_930, 1).unwrap()]
                ),
            ),
            &cmp(
                f.clone(),
                CmpOp::Gt,
                arr_val(
                    ArrayElemType::Float64,
                    vec![Value::float(9_007_199_254_740_992.0)]
                ),
            ),
        ));

        // NaN inside Float64[] MUST return None from safe_implication_cmp and MUST NOT imply.
        let arr_nan = arr_val(ArrayElemType::Float64, vec![Value::float(f64::NAN)]);
        let arr_one = arr_val(ArrayElemType::Float64, vec![Value::float(1.0)]);
        if let (IndexExpr::Literal(a), IndexExpr::Literal(b)) = (&arr_nan, &arr_one) {
            assert_eq!(a.safe_implication_cmp(a), None);
            assert_eq!(a.safe_implication_cmp(b), None);
            assert_eq!(b.safe_implication_cmp(a), None);
        }
        assert!(!predicate_implies(
            &cmp(f.clone(), CmpOp::Eq, arr_one.clone()),
            &cmp(f.clone(), CmpOp::Ne, arr_nan.clone()),
        ));
        assert!(!predicate_implies(
            &cmp(f.clone(), CmpOp::Eq, arr_nan),
            &cmp(f.clone(), CmpOp::Gt, arr_one),
        ));

        // TZ-dependent temporal arrays (Timestamptz[] vs Date[]) MUST NOT imply.
        assert!(!predicate_implies(
            &cmp(
                f.clone(),
                CmpOp::Eq,
                arr_val(
                    ArrayElemType::Timestamptz,
                    vec![Value::Timestamptz(
                        rizzdb_core::TimestampMicros::from_micros(0).unwrap()
                    )],
                ),
            ),
            &cmp(
                f.clone(),
                CmpOp::Ge,
                arr_val(
                    ArrayElemType::Date,
                    vec![Value::Date(rizzdb_core::Date::from_days(0).unwrap())],
                ),
            ),
        ));

        // Same-family safe arrays (Int32[] vs Int64[], non-collapsing Decimal[], NULL-last) STILL imply.
        assert!(predicate_implies(
            &cmp(
                f.clone(),
                CmpOp::Eq,
                arr_val(ArrayElemType::Int32, vec![Value::Int32(10)]),
            ),
            &cmp(
                f.clone(),
                CmpOp::Gt,
                arr_val(ArrayElemType::Int64, vec![Value::Int64(5)]),
            ),
        ));
        assert!(predicate_implies(
            &cmp(
                f.clone(),
                CmpOp::Eq,
                arr_val(dec_elem, vec![Value::decimal(100, 1).unwrap()]),
            ),
            &cmp(
                f.clone(),
                CmpOp::Gt,
                arr_val(dec_elem, vec![Value::decimal(50, 1).unwrap()]),
            ),
        ));
        assert!(predicate_implies(
            &cmp(
                f.clone(),
                CmpOp::Eq,
                arr_val(ArrayElemType::Int32, vec![Value::Null]),
            ),
            &cmp(
                f,
                CmpOp::Gt,
                arr_val(ArrayElemType::Int32, vec![Value::Int32(1)]),
            ),
        ));
    }
}
