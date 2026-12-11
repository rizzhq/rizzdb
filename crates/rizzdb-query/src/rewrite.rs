//! Rule-based logical plan rewrites:
//!
//! 1. 3-valued constant folding, boolean simplification and comparison normalization
//!    (`simplify_expr`).
//! 2. Top-level filter contradiction elimination (preserving un-grouped aggregates over 0 rows,
//!    and keeping forced-path scans intact for tests).
//! 3. Filter merging (`Filter(p1, Filter(p2, x))` → `Filter(p1 AND p2, x)`).
//! 4. Predicate pushdown (into `TableScan.filters` and across `Join` nodes).
//! 5. Projection pruning (top-down required columns on `TableScan.projection`).
//! 6. Limit folding (`Limit(a, Limit(b, x))` → `Limit(a.min(b), x)`, `Limit(0, x)` → `Empty`).

use std::collections::BTreeMap;
use std::ops::Bound;

use rizzdb_core::{ColumnId, DataType, Value};

use crate::ast::InList;
use crate::logical::{JoinKind, LogicalPlan};
use crate::{BoundExpr, CmpOp};

/// Runs the rule-based logical optimization passes to a clean rewritten [`LogicalPlan`].
pub fn optimize(plan: LogicalPlan) -> LogicalPlan {
    let plan = simplify_and_fold(plan);
    let plan = push_down_predicates(plan);
    prune_projections(plan, None)
}

/// Simplifies a bound expression under exact 3-valued SQL semantics (ADR-0010).
pub fn simplify_expr(expr: BoundExpr) -> BoundExpr {
    match expr {
        BoundExpr::Column(c, t) => BoundExpr::Column(c, t),
        BoundExpr::Literal(v) => BoundExpr::Literal(v),
        BoundExpr::InList(list) => BoundExpr::InList(list),
        BoundExpr::IsNull(inner) => match simplify_expr(*inner) {
            BoundExpr::Literal(v) => BoundExpr::Literal(Value::Bool(v == Value::Null)),
            other => BoundExpr::IsNull(Box::new(other)),
        },
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let expr = simplify_expr(*expr);
            let pattern = simplify_expr(*pattern);
            match (&expr, &pattern) {
                (BoundExpr::Literal(v), BoundExpr::Literal(p)) => {
                    BoundExpr::Literal(crate::ast::eval_like(v, p, negated))
                }
                _ => BoundExpr::Like {
                    expr: Box::new(expr),
                    pattern: Box::new(pattern),
                    negated,
                },
            }
        }
        BoundExpr::Cmp(op, a, b) => {
            let a = simplify_expr(*a);
            let b = simplify_expr(*b);
            let (op, a, b) = match (a, b) {
                (BoundExpr::Literal(va), BoundExpr::Literal(vb)) => {
                    return match va.sql_cmp(&vb) {
                        None => BoundExpr::Literal(Value::Null),
                        Some(ord) => BoundExpr::Literal(Value::Bool(op.holds(ord))),
                    };
                }
                // Normalize `literal op column` -> `column op.flipped() literal`.
                (BoundExpr::Literal(v), BoundExpr::Column(c, t)) => {
                    (op.flipped(), BoundExpr::Column(c, t), BoundExpr::Literal(v))
                }
                (a, b) => (op, a, b),
            };
            // Exact in 3VL: `""` (and `b""`) is the minimum value of `Text` (`Bytes`), so
            // `col != ''` and `col > ''` agree on NULL, empty, and non-empty values while
            // turning `!=` into a pushable `ValueRange`.
            let op = match (&op, &a, &b) {
                (
                    CmpOp::Ne,
                    BoundExpr::Column(_, DataType::Text),
                    BoundExpr::Literal(Value::Text(s)),
                ) if s.is_empty() => CmpOp::Gt,
                (
                    CmpOp::Ne,
                    BoundExpr::Column(_, DataType::Bytes),
                    BoundExpr::Literal(Value::Bytes(bs)),
                ) if bs.is_empty() => CmpOp::Gt,
                _ => op,
            };
            BoundExpr::Cmp(op, Box::new(a), Box::new(b))
        }
        BoundExpr::Not(inner) => match simplify_expr(*inner) {
            BoundExpr::Literal(Value::Bool(b)) => BoundExpr::Literal(Value::Bool(!b)),
            BoundExpr::Literal(Value::Null) => BoundExpr::Literal(Value::Null),
            // Exact in 3VL: NOT (NOT x) == x.
            BoundExpr::Not(x) => *x,
            // Exact in 3VL: if either side is NULL, both sides yield NULL.
            BoundExpr::Cmp(op, a, b) => simplify_expr(BoundExpr::Cmp(op.negated(), a, b)),
            // De Morgan's laws are exact in 3VL.
            BoundExpr::And(a, b) => simplify_expr(BoundExpr::Or(
                Box::new(BoundExpr::Not(a)),
                Box::new(BoundExpr::Not(b)),
            )),
            BoundExpr::Or(a, b) => simplify_expr(BoundExpr::And(
                Box::new(BoundExpr::Not(a)),
                Box::new(BoundExpr::Not(b)),
            )),
            other => BoundExpr::Not(Box::new(other)),
        },
        BoundExpr::And(a, b) => {
            let a = simplify_expr(*a);
            let b = simplify_expr(*b);
            match (a, b) {
                (BoundExpr::Literal(Value::Bool(false)), _)
                | (_, BoundExpr::Literal(Value::Bool(false))) => {
                    BoundExpr::Literal(Value::Bool(false))
                }
                (BoundExpr::Literal(Value::Bool(true)), x)
                | (x, BoundExpr::Literal(Value::Bool(true))) => x,
                (BoundExpr::Literal(Value::Null), BoundExpr::Literal(Value::Null)) => {
                    BoundExpr::Literal(Value::Null)
                }
                (a, b) if a == b => a,
                (a, b) => BoundExpr::And(Box::new(a), Box::new(b)),
            }
        }
        BoundExpr::Or(a, b) => {
            let a = simplify_expr(*a);
            let b = simplify_expr(*b);
            match (a, b) {
                (BoundExpr::Literal(Value::Bool(true)), _)
                | (_, BoundExpr::Literal(Value::Bool(true))) => {
                    BoundExpr::Literal(Value::Bool(true))
                }
                (BoundExpr::Literal(Value::Bool(false)), x)
                | (x, BoundExpr::Literal(Value::Bool(false))) => x,
                (BoundExpr::Literal(Value::Null), BoundExpr::Literal(Value::Null)) => {
                    BoundExpr::Literal(Value::Null)
                }
                (a, b) if a == b => a,
                (a, b) => match (list_column(&a), list_column(&b)) {
                    // An `OR` of two lists of values of one column is the list of both.
                    (Some(c), Some(c2)) if c == c2 => {
                        let (t, mut values) = list_values(a);
                        values.extend(list_values(b).1);
                        BoundExpr::InList(std::sync::Arc::new(InList::new(c, t, values)))
                    }
                    _ => BoundExpr::Or(Box::new(a), Box::new(b)),
                },
            }
        }
    }
}

/// Whether an expression is a list of values of one column, and the column: `column =
/// literal` with a NULL or a literal the column's type admits (the planner's rule for a key,
/// an index value and a pushed-down range), or a list.
fn list_column(e: &BoundExpr) -> Option<ColumnId> {
    match e {
        BoundExpr::InList(list) => Some(list.column()),
        BoundExpr::Cmp(CmpOp::Eq, a, b) => match (a.as_ref(), b.as_ref()) {
            (BoundExpr::Column(c, t), BoundExpr::Literal(v))
                if *v == Value::Null || t.admits(v) =>
            {
                Some(*c)
            }
            _ => None,
        },
        _ => None,
    }
}

/// The type and the values (NULL for a NULL in the list) of an expression [`list_column`]
/// names a column for.
fn list_values(e: BoundExpr) -> (DataType, Vec<Value>) {
    match e {
        BoundExpr::InList(list) => {
            let list = std::sync::Arc::unwrap_or_clone(list);
            let (data_type, has_null) = (list.data_type(), list.has_null());
            let mut values = list.into_values();
            if has_null {
                values.push(Value::Null);
            }
            (data_type, values)
        }
        BoundExpr::Cmp(_, a, b) => match (*a, *b) {
            (BoundExpr::Column(_, t), BoundExpr::Literal(v)) => (t, vec![v]),
            _ => unreachable!("a list by `list_column`"),
        },
        _ => unreachable!("a list by `list_column`"),
    }
}

/// Whether `plan` contains a forced `TableScan` (tests force access paths even on contradictory
/// filters, so we keep those scans rather than folding them to `Empty`).
fn has_forced_scan(plan: &LogicalPlan) -> bool {
    match plan {
        LogicalPlan::TableScan { force, .. } => force.is_some(),
        LogicalPlan::Filter { input, .. }
        | LogicalPlan::Project { input, .. }
        | LogicalPlan::Aggregate { input, .. }
        | LogicalPlan::Sort { input, .. }
        | LogicalPlan::Limit { input, .. } => has_forced_scan(input),
        LogicalPlan::Join { left, right, .. } => has_forced_scan(left) || has_forced_scan(right),
        LogicalPlan::Empty { .. } => false,
    }
}

/// Tighter of two bounds on the same comparable type.
fn tighter(a: Bound<Value>, b: Bound<Value>, lower: bool) -> Bound<Value> {
    use Bound::{Excluded, Included, Unbounded};
    match (a, b) {
        (Unbounded, x) | (x, Unbounded) => x,
        (a, b) => {
            let (av, bv) = match (&a, &b) {
                (Included(x) | Excluded(x), Included(y) | Excluded(y)) => (x, y),
                _ => unreachable!("bounded"),
            };
            match av.cmp(bv) {
                std::cmp::Ordering::Equal => {
                    if matches!(a, Excluded(_)) {
                        a
                    } else {
                        b
                    }
                }
                std::cmp::Ordering::Greater => {
                    if lower {
                        a
                    } else {
                        b
                    }
                }
                std::cmp::Ordering::Less => {
                    if lower {
                        b
                    } else {
                        a
                    }
                }
            }
        }
    }
}

/// Checks whether a set of top-level `Filter` conjuncts can never evaluate to `TRUE` for any row.
///
/// Only valid at top-level `Filter` position (where both `FALSE` and `NULL` discard the row).
fn is_contradictory_filter(expr: &BoundExpr) -> bool {
    let mut conjuncts = Vec::new();
    expr.push_conjuncts(&mut conjuncts);

    // Track (lower, upper) bounds, `<>` values, and `IS NULL` per column.
    let mut bounds: BTreeMap<ColumnId, (Bound<Value>, Bound<Value>)> = BTreeMap::new();
    let mut not_eq: Vec<(ColumnId, &Value)> = Vec::new();
    let mut is_null_cols: Vec<ColumnId> = Vec::new();
    let mut compared_non_null: Vec<ColumnId> = Vec::new();

    for c in &conjuncts {
        match c {
            BoundExpr::Literal(Value::Bool(false) | Value::Null) => return true,
            BoundExpr::IsNull(inner) => {
                if let BoundExpr::Column(col, _) = inner.as_ref() {
                    is_null_cols.push(*col);
                }
            }
            BoundExpr::Cmp(op, lhs, rhs) => {
                if let (BoundExpr::Column(col, dt), BoundExpr::Literal(v)) =
                    (lhs.as_ref(), rhs.as_ref())
                {
                    if *v == Value::Null {
                        // `col op NULL` is always NULL, so a top-level filter rejects every row.
                        return true;
                    }
                    compared_non_null.push(*col);
                    if !dt.admits(v) {
                        continue;
                    }
                    if *op == CmpOp::Ne {
                        not_eq.push((*col, v));
                        continue;
                    }
                    let (l, u) = match op {
                        CmpOp::Eq => (Bound::Included(v.clone()), Bound::Included(v.clone())),
                        CmpOp::Gt => (Bound::Excluded(v.clone()), Bound::Unbounded),
                        CmpOp::Ge => (Bound::Included(v.clone()), Bound::Unbounded),
                        CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(v.clone())),
                        CmpOp::Le => (Bound::Unbounded, Bound::Included(v.clone())),
                        CmpOp::Ne => unreachable!(),
                    };
                    let entry = bounds
                        .entry(*col)
                        .or_insert((Bound::Unbounded, Bound::Unbounded));
                    entry.0 = tighter(std::mem::replace(&mut entry.0, Bound::Unbounded), l, true);
                    entry.1 = tighter(std::mem::replace(&mut entry.1, Bound::Unbounded), u, false);
                }
            }
            _ => {}
        }
    }

    // `col IS NULL AND (col op non_null_lit)` is never TRUE.
    if is_null_cols.iter().any(|c| compared_non_null.contains(c)) {
        return true;
    }

    // Check empty ranges and `col = v AND col <> v`.
    for (col, (lower, upper)) in &bounds {
        if let (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) =
            (lower, upper)
        {
            match a.cmp(b) {
                std::cmp::Ordering::Greater => return true,
                std::cmp::Ordering::Equal => {
                    if matches!(lower, Bound::Excluded(_)) || matches!(upper, Bound::Excluded(_)) {
                        return true;
                    }
                    if not_eq.iter().any(|(c, v)| c == col && *v == a) {
                        return true;
                    }
                }
                std::cmp::Ordering::Less => {}
            }
        }
    }

    false
}

/// Pass 1: expression simplification, filter merging, contradiction elimination, limit folding,
/// and `Empty` propagation (preserving un-grouped aggregates over 0 rows).
fn simplify_and_fold(plan: LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::TableScan {
            table,
            def,
            projection,
            filters,
            force,
        } => {
            let mut simplified = Vec::with_capacity(filters.len());
            for f in filters {
                let s = simplify_expr(f);
                if matches!(s, BoundExpr::Literal(Value::Bool(true))) {
                    continue;
                }
                simplified.push(s);
            }
            if force.is_none()
                && let Some(combined) = combine_conjuncts(simplified.clone())
                && is_contradictory_filter(&combined)
            {
                let schema = LogicalPlan::TableScan {
                    table,
                    def,
                    projection,
                    filters: Vec::new(),
                    force,
                }
                .schema();
                return LogicalPlan::Empty { schema };
            }
            LogicalPlan::TableScan {
                table,
                def,
                projection,
                filters: simplified,
                force,
            }
        }
        LogicalPlan::Filter { predicate, input } => {
            let input = simplify_and_fold(*input);
            let predicate = simplify_expr(predicate);

            // Merge nested filters: Filter(p1, Filter(p2, x)) -> Filter(p2 AND p1, x).
            let (predicate, input) = match input {
                LogicalPlan::Filter {
                    predicate: inner,
                    input: grand,
                } => (
                    simplify_expr(BoundExpr::And(Box::new(inner), Box::new(predicate))),
                    *grand,
                ),
                other => (predicate, other),
            };

            if matches!(input, LogicalPlan::Empty { .. }) {
                return input;
            }
            if matches!(predicate, BoundExpr::Literal(Value::Bool(true))) {
                return input;
            }
            if !has_forced_scan(&input) && is_contradictory_filter(&predicate) {
                return LogicalPlan::Empty {
                    schema: input.schema(),
                };
            }
            LogicalPlan::Filter {
                predicate,
                input: Box::new(input),
            }
        }
        LogicalPlan::Project {
            columns,
            schema,
            input,
        } => {
            let input = simplify_and_fold(*input);
            if matches!(input, LogicalPlan::Empty { .. }) {
                return LogicalPlan::Empty { schema };
            }
            LogicalPlan::Project {
                columns,
                schema,
                input: Box::new(input),
            }
        }
        LogicalPlan::Aggregate {
            group_by,
            aggs,
            schema,
            input,
        } => {
            let input = simplify_and_fold(*input);
            // Grouped aggregate over empty input is empty; un-grouped aggregate (e.g. COUNT(*))
            // still produces 1 row over 0 inputs, so keep the Aggregate node!
            if matches!(input, LogicalPlan::Empty { .. }) && !group_by.is_empty() {
                return LogicalPlan::Empty { schema };
            }
            LogicalPlan::Aggregate {
                group_by,
                aggs,
                schema,
                input: Box::new(input),
            }
        }
        LogicalPlan::Sort { keys, input } => {
            let input = simplify_and_fold(*input);
            if matches!(input, LogicalPlan::Empty { .. }) {
                return input;
            }
            LogicalPlan::Sort {
                keys,
                input: Box::new(input),
            }
        }
        LogicalPlan::Limit { count, input } => {
            let input = simplify_and_fold(*input);
            if count == 0 && !has_forced_scan(&input) {
                return LogicalPlan::Empty {
                    schema: input.schema(),
                };
            }
            if matches!(input, LogicalPlan::Empty { .. }) {
                return input;
            }
            match input {
                LogicalPlan::Limit {
                    count: inner,
                    input: grand,
                } => LogicalPlan::Limit {
                    count: count.min(inner),
                    input: grand,
                },
                other => LogicalPlan::Limit {
                    count,
                    input: Box::new(other),
                },
            }
        }
        LogicalPlan::Join {
            kind,
            left,
            right,
            on,
            filter,
            schema,
        } => {
            let left = simplify_and_fold(*left);
            let right = simplify_and_fold(*right);
            let filter = filter
                .map(simplify_expr)
                .filter(|f| !matches!(f, BoundExpr::Literal(Value::Bool(true))));
            if matches!(left, LogicalPlan::Empty { .. }) {
                return LogicalPlan::Empty { schema };
            }
            if matches!(right, LogicalPlan::Empty { .. })
                && matches!(kind, JoinKind::Inner | JoinKind::Semi)
            {
                return LogicalPlan::Empty { schema };
            }
            LogicalPlan::Join {
                kind,
                left: Box::new(left),
                right: Box::new(right),
                on,
                filter,
                schema,
            }
        }
        empty @ LogicalPlan::Empty { .. } => empty,
    }
}

/// Pass 2: push `Filter` conjuncts into `TableScan.filters` and across `Join` nodes.
fn push_down_predicates(plan: LogicalPlan) -> LogicalPlan {
    match plan {
        LogicalPlan::Filter { predicate, input } => {
            let input = push_down_predicates(*input);
            match input {
                LogicalPlan::TableScan {
                    table,
                    def,
                    projection,
                    mut filters,
                    force,
                } => {
                    let mut conjuncts = Vec::new();
                    predicate.push_conjuncts(&mut conjuncts);
                    filters.extend(conjuncts.into_iter().cloned());
                    LogicalPlan::TableScan {
                        table,
                        def,
                        projection,
                        filters,
                        force,
                    }
                }
                LogicalPlan::Join {
                    kind,
                    left,
                    right,
                    on,
                    filter,
                    schema,
                } => {
                    let left_len = left.schema().len();
                    let mut left_preds = Vec::new();
                    let mut right_preds = Vec::new();
                    let mut remaining = Vec::new();

                    let mut conjuncts = Vec::new();
                    predicate.push_conjuncts(&mut conjuncts);
                    for c in conjuncts {
                        let mut cols = Vec::new();
                        c.columns(&mut cols);
                        let all_left =
                            !cols.is_empty() && cols.iter().all(|id| id.index() < left_len);
                        let all_right =
                            !cols.is_empty() && cols.iter().all(|id| id.index() >= left_len);
                        if all_left {
                            left_preds.push(c.clone());
                        } else if all_right && matches!(kind, JoinKind::Inner) {
                            right_preds.push(shift_columns(c, left_len));
                        } else {
                            remaining.push(c.clone());
                        }
                    }

                    let left = push_positional_predicates(*left, left_preds);
                    let right = push_positional_predicates(*right, right_preds);

                    let join = LogicalPlan::Join {
                        kind,
                        left: Box::new(left),
                        right: Box::new(right),
                        on,
                        filter,
                        schema,
                    };
                    match combine_conjuncts(remaining) {
                        Some(p) => LogicalPlan::Filter {
                            predicate: p,
                            input: Box::new(join),
                        },
                        None => join,
                    }
                }
                other => LogicalPlan::Filter {
                    predicate,
                    input: Box::new(other),
                },
            }
        }
        LogicalPlan::Project {
            columns,
            schema,
            input,
        } => LogicalPlan::Project {
            columns,
            schema,
            input: Box::new(push_down_predicates(*input)),
        },
        LogicalPlan::Aggregate {
            group_by,
            aggs,
            schema,
            input,
        } => LogicalPlan::Aggregate {
            group_by,
            aggs,
            schema,
            input: Box::new(push_down_predicates(*input)),
        },
        LogicalPlan::Sort { keys, input } => LogicalPlan::Sort {
            keys,
            input: Box::new(push_down_predicates(*input)),
        },
        LogicalPlan::Limit { count, input } => LogicalPlan::Limit {
            count,
            input: Box::new(push_down_predicates(*input)),
        },
        LogicalPlan::Join {
            kind,
            left,
            right,
            on,
            filter,
            schema,
        } => {
            let left_len = left.schema().len();
            let mut left_preds = Vec::new();
            let mut right_preds = Vec::new();
            let mut remaining = Vec::new();
            if let Some(f) = filter {
                let mut conjuncts = Vec::new();
                f.push_conjuncts(&mut conjuncts);
                for c in conjuncts {
                    let mut cols = Vec::new();
                    c.columns(&mut cols);
                    let all_left = !cols.is_empty() && cols.iter().all(|id| id.index() < left_len);
                    let all_right =
                        !cols.is_empty() && cols.iter().all(|id| id.index() >= left_len);
                    if all_right {
                        right_preds.push(shift_columns(c, left_len));
                    } else if all_left && matches!(kind, JoinKind::Inner) {
                        left_preds.push(c.clone());
                    } else {
                        remaining.push(c.clone());
                    }
                }
            }
            let left = push_positional_predicates(push_down_predicates(*left), left_preds);
            let right = push_positional_predicates(push_down_predicates(*right), right_preds);
            LogicalPlan::Join {
                kind,
                left: Box::new(left),
                right: Box::new(right),
                on,
                filter: combine_conjuncts(remaining),
                schema,
            }
        }
        other @ (LogicalPlan::TableScan { .. } | LogicalPlan::Empty { .. }) => other,
    }
}

/// Pushes join-derived predicates (carrying 0-based positions into `plan.schema()`) into a join
/// child. When the child is a `TableScan`, positional indices are remapped to the table's
/// physical `ColumnId`s (accounting for `projection` and dropped columns); when the child is
/// another `Join`, predicates continue down through `push_down_predicates` in positional space.
fn push_positional_predicates(plan: LogicalPlan, preds: Vec<BoundExpr>) -> LogicalPlan {
    if preds.is_empty() {
        return plan;
    }
    match plan {
        LogicalPlan::TableScan {
            table,
            def,
            projection,
            mut filters,
            force,
        } => {
            let pos_to_col: Vec<ColumnId> = match &projection {
                Some(cols) => cols.clone(),
                None => def.live_columns().map(|(id, _)| id).collect(),
            };
            for pred in preds {
                let remapped = remap_columns(&pred, &|c| pos_to_col[c.index()]);
                let mut conjuncts = Vec::new();
                remapped.push_conjuncts(&mut conjuncts);
                filters.extend(conjuncts.into_iter().cloned());
            }
            LogicalPlan::TableScan {
                table,
                def,
                projection,
                filters,
                force,
            }
        }
        other => match combine_conjuncts(preds) {
            Some(p) => push_down_predicates(LogicalPlan::Filter {
                predicate: p,
                input: Box::new(other),
            }),
            None => other,
        },
    }
}

/// Remaps every column reference inside `expr` via `map`.
fn remap_columns(expr: &BoundExpr, map: &impl Fn(ColumnId) -> ColumnId) -> BoundExpr {
    match expr {
        BoundExpr::Column(c, t) => BoundExpr::Column(map(*c), *t),
        BoundExpr::Literal(v) => BoundExpr::Literal(v.clone()),
        BoundExpr::Cmp(op, a, b) => BoundExpr::Cmp(
            *op,
            Box::new(remap_columns(a, map)),
            Box::new(remap_columns(b, map)),
        ),
        BoundExpr::And(a, b) => BoundExpr::And(
            Box::new(remap_columns(a, map)),
            Box::new(remap_columns(b, map)),
        ),
        BoundExpr::Or(a, b) => BoundExpr::Or(
            Box::new(remap_columns(a, map)),
            Box::new(remap_columns(b, map)),
        ),
        BoundExpr::Not(a) => BoundExpr::Not(Box::new(remap_columns(a, map))),
        BoundExpr::InList(list) => {
            let column = map(list.column());
            BoundExpr::InList(std::sync::Arc::new(list.on(column)))
        }
        BoundExpr::IsNull(a) => BoundExpr::IsNull(Box::new(remap_columns(a, map))),
        BoundExpr::Like {
            expr,
            pattern,
            negated,
        } => BoundExpr::Like {
            expr: Box::new(remap_columns(expr, map)),
            pattern: Box::new(remap_columns(pattern, map)),
            negated: *negated,
        },
    }
}

/// Shifts column indices down by `offset` (for predicates pushed to the right side of a join).
fn shift_columns(expr: &BoundExpr, offset: usize) -> BoundExpr {
    remap_columns(expr, &|c| {
        let shifted = u16::try_from(c.index() - offset).expect("valid right column index");
        ColumnId::new(shifted)
    })
}

/// Pass 3: top-down projection pruning, populating `TableScan.projection` with the minimal
/// required columns in first-use order.
fn prune_projections(plan: LogicalPlan, required: Option<Vec<ColumnId>>) -> LogicalPlan {
    match plan {
        LogicalPlan::TableScan {
            table,
            def,
            filters,
            force,
            ..
        } => {
            let projection = required.map(|req| {
                let mut cols = Vec::new();
                for f in &filters {
                    f.columns(&mut cols);
                }
                for c in req {
                    if !cols.contains(&c) {
                        cols.push(c);
                    }
                }
                cols
            });
            LogicalPlan::TableScan {
                table,
                def,
                projection,
                filters,
                force,
            }
        }
        LogicalPlan::Filter { predicate, input } => {
            let req = required.map(|mut cols| {
                predicate.columns(&mut cols);
                cols
            });
            LogicalPlan::Filter {
                predicate,
                input: Box::new(prune_projections(*input, req)),
            }
        }
        LogicalPlan::Project {
            columns,
            schema,
            input,
        } => {
            let req = columns.clone();
            LogicalPlan::Project {
                columns,
                schema,
                input: Box::new(prune_projections(*input, Some(req))),
            }
        }
        LogicalPlan::Aggregate {
            group_by,
            aggs,
            schema,
            input,
        } => {
            let mut req = Vec::new();
            for c in group_by
                .iter()
                .chain(aggs.iter().filter_map(|a| a.column.as_ref()))
            {
                if !req.contains(c) {
                    req.push(*c);
                }
            }
            LogicalPlan::Aggregate {
                group_by,
                aggs,
                schema,
                input: Box::new(prune_projections(*input, Some(req))),
            }
        }
        LogicalPlan::Sort { keys, input } => LogicalPlan::Sort {
            keys,
            input: Box::new(prune_projections(*input, required)),
        },
        LogicalPlan::Limit { count, input } => LogicalPlan::Limit {
            count,
            input: Box::new(prune_projections(*input, required)),
        },
        LogicalPlan::Join {
            kind,
            left,
            right,
            on,
            filter,
            schema,
        } => LogicalPlan::Join {
            kind,
            left: Box::new(prune_projections(*left, None)),
            right: Box::new(prune_projections(*right, None)),
            on,
            filter,
            schema,
        },
        empty @ LogicalPlan::Empty { .. } => empty,
    }
}

/// Combines conjuncts with `AND`, in their order; `None` if empty. The tree's depth is the
/// logarithm of their number (up to three it is the left-deep chain): thousands of conjuncts
/// in a chain would make every recursive pass over the filter as deep as the filter is long.
pub(crate) fn combine_conjuncts(mut exprs: Vec<BoundExpr>) -> Option<BoundExpr> {
    match exprs.len() {
        0 => None,
        1 => exprs.pop(),
        n => {
            let right = exprs.split_off(n.div_ceil(2));
            let (left, right) = (combine_conjuncts(exprs)?, combine_conjuncts(right)?);
            Some(BoundExpr::And(Box::new(left), Box::new(right)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Query, col, count_star, lit, sum};
    use rizzdb_core::schema::ColumnDef;
    use rizzdb_core::{DataType, TableDef, TableId};

    fn table(name: &str, cols: &[(&str, DataType)]) -> TableDef {
        TableDef {
            id: TableId::ZERO,
            name: name.to_owned(),
            columns: cols
                .iter()
                .map(|(n, t)| ColumnDef {
                    name: (*n).to_owned(),
                    data_type: *t,
                    nullable: true,
                })
                .collect(),
            primary_key: vec![ColumnId::ZERO],
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        }
    }

    #[test]
    fn constant_folding_and_de_morgan() {
        let def = table("t", &[("id", DataType::Int64), ("a", DataType::Int64)]);
        // NOT (a < 10 OR 2 = 3)  ==>  NOT (a < 10 OR false)  ==>  a >= 10
        let q = Query::table("t")
            .filter(!(col("a").lt(lit(10)).or(lit(2).eq(lit(3)))))
            .select(["id"]);
        let bound = q.bind(&def).unwrap();
        let lp = LogicalPlan::from_bound(TableId::ZERO, def, &bound, None);
        let opt = optimize(lp);
        assert_eq!(
            opt.to_string(),
            "Project [id]\n  TableScan t proj=[a, id] filters=[(a >= 10)]\n"
        );
    }

    /// An `OR` of equalities on one column is one list (repeats removed, a NULL recorded,
    /// `literal = column` too); with another column, another comparison or a literal the
    /// type does not admit it stays an `OR`.
    #[test]
    fn an_or_of_equalities_on_one_column_is_a_list() {
        let def = table(
            "t",
            &[
                ("id", DataType::Int64),
                ("a", DataType::Int64),
                (
                    "d",
                    DataType::Decimal {
                        precision: 4,
                        scale: 2,
                    },
                ),
            ],
        );
        let simplified = |q: Query| simplify_expr(q.bind(&def).unwrap().filter.unwrap());
        let a = |v: i64| col("a").eq(lit(v));
        let list = |e: &BoundExpr| match e {
            BoundExpr::InList(list) => (list.column(), list.values().to_vec(), list.has_null()),
            other => panic!("not a list: {other}"),
        };
        let ints = |v: &[i64]| v.iter().map(|x| Value::Int64(*x)).collect::<Vec<_>>();
        let e =
            simplified(Query::table("t").filter(a(5).or(a(1)).or(a(5).or(lit(3).eq(col("a"))))));
        assert_eq!(list(&e), (ColumnId::new(1), ints(&[1, 3, 5]), false));
        assert_eq!(e.to_string(), "(#1 IN (Int64(1), Int64(3), Int64(5)))");
        let with_null =
            simplified(Query::table("t").filter(a(5).or(col("a").eq(lit(Value::Null))).or(a(1))));
        assert_eq!(list(&with_null), (ColumnId::new(1), ints(&[1, 5]), true));
        // Under NOT the list stays one expression.
        let negated = simplified(Query::table("t").filter(!(a(5).or(a(1)))));
        assert!(matches!(&negated, BoundExpr::Not(inner) if list(inner).1 == ints(&[1, 5])));
        for other in [
            a(5).or(col("id").eq(lit(1))),
            a(5).or(col("a").gt(lit(7))),
            a(5).or(col("a").is_null()),
        ] {
            let e = simplified(Query::table("t").filter(other));
            assert!(matches!(e, BoundExpr::Or(..)), "{e}");
        }
        // 123.45 is beyond DECIMAL(4, 2): binding compares it, no key or range takes it.
        let wide = Value::Decimal(rizzdb_core::Decimal::new(12_345, 2).unwrap());
        let narrow = Value::Decimal(rizzdb_core::Decimal::new(150, 2).unwrap());
        let e = simplified(
            Query::table("t").filter(col("d").eq(lit(narrow.clone())).or(col("d").eq(lit(wide)))),
        );
        assert!(matches!(e, BoundExpr::Or(..)), "{e}");
        let e = simplified(
            Query::table("t").filter(
                col("d")
                    .eq(lit(narrow.clone()))
                    .or(col("d").eq(lit(narrow.clone()))),
            ),
        );
        // The same comparison twice is that comparison.
        assert!(matches!(e, BoundExpr::Cmp(..)), "{e}");
    }

    #[test]
    fn contradiction_folds_to_empty_except_ungrouped_aggregate() {
        let def = table("t", &[("id", DataType::Int64), ("a", DataType::Int64)]);
        let q = Query::table("t")
            .filter(col("a").gt(lit(10)).and(col("a").lt(lit(5))))
            .select(["id"]);
        let opt = optimize(LogicalPlan::from_bound(
            TableId::ZERO,
            def.clone(),
            &q.bind(&def).unwrap(),
            None,
        ));
        assert!(matches!(opt, LogicalPlan::Empty { .. }), "{opt}");

        // Un-grouped aggregate over contradictory filter keeps Aggregate over Empty!
        let agg = Query::table("t")
            .filter(col("a").eq(lit(1)).and(col("a").eq(lit(2))))
            .agg(count_star())
            .agg(sum("id"));
        let bound_agg = agg.bind(&def).unwrap();
        let opt_agg = optimize(LogicalPlan::from_bound(
            TableId::ZERO,
            def,
            &bound_agg,
            None,
        ));
        assert!(
            matches!(
                opt_agg,
                LogicalPlan::Aggregate { ref input, .. } if matches!(**input, LogicalPlan::Empty { .. })
            ),
            "{opt_agg}"
        );
    }

    #[test]
    fn predicate_pushdown_across_inner_join() {
        let orders = table(
            "orders",
            &[("id", DataType::Int64), ("cid", DataType::Int64)],
        );
        let custs = table(
            "custs",
            &[("id", DataType::Int64), ("tier", DataType::Int64)],
        );
        let left = LogicalPlan::TableScan {
            table: TableId::new(0),
            def: orders,
            projection: None,
            filters: Vec::new(),
            force: None,
        };
        let right = LogicalPlan::TableScan {
            table: TableId::new(1),
            def: custs,
            projection: None,
            filters: Vec::new(),
            force: None,
        };
        let join = LogicalPlan::join(JoinKind::Inner, left, right, vec![(1, 0)], None).unwrap();
        // Filter on left col 0 (orders.id = 5) AND right col 3 (custs.tier = 2, shifted to 1).
        let pred = BoundExpr::And(
            Box::new(BoundExpr::Cmp(
                CmpOp::Eq,
                Box::new(BoundExpr::Column(ColumnId::new(0), DataType::Int64)),
                Box::new(BoundExpr::Literal(Value::Int64(5))),
            )),
            Box::new(BoundExpr::Cmp(
                CmpOp::Eq,
                Box::new(BoundExpr::Column(ColumnId::new(3), DataType::Int64)),
                Box::new(BoundExpr::Literal(Value::Int64(2))),
            )),
        );
        let plan = LogicalPlan::Filter {
            predicate: pred,
            input: Box::new(join),
        };
        let opt = optimize(plan);
        assert_eq!(
            opt.to_string(),
            "Join Inner on=[(1, 0)]\n  TableScan orders filters=[(id = 5)]\n  TableScan custs filters=[(tier = 2)]\n"
        );
    }

    #[test]
    fn limit_zero_and_nested_limits() {
        let def = table("t", &[("id", DataType::Int64)]);
        let q = Query::table("t").select(["id"]).limit(0);
        let opt = optimize(LogicalPlan::from_bound(
            TableId::ZERO,
            def.clone(),
            &q.bind(&def).unwrap(),
            None,
        ));
        assert!(matches!(opt, LogicalPlan::Empty { .. }), "{opt}");

        let base = LogicalPlan::from_bound(
            TableId::ZERO,
            def.clone(),
            &Query::table("t")
                .select(["id"])
                .limit(10)
                .bind(&def)
                .unwrap(),
            None,
        );
        let nested = LogicalPlan::Limit {
            count: 3,
            input: Box::new(base),
        };
        let opt_nested = optimize(nested);
        assert!(
            matches!(opt_nested, LogicalPlan::Limit { count: 3, .. }),
            "{opt_nested}"
        );
    }

    #[test]
    fn ne_empty_rewrites_to_gt_empty() {
        let def = table("t", &[("s", DataType::Text), ("b", DataType::Bytes)]);
        for expr in [
            BoundExpr::Cmp(
                CmpOp::Ne,
                Box::new(BoundExpr::Column(ColumnId::new(0), DataType::Text)),
                Box::new(BoundExpr::Literal(Value::text(""))),
            ),
            BoundExpr::Not(Box::new(BoundExpr::Cmp(
                CmpOp::Eq,
                Box::new(BoundExpr::Column(ColumnId::new(0), DataType::Text)),
                Box::new(BoundExpr::Literal(Value::text(""))),
            ))),
        ] {
            let simplified = simplify_expr(expr);
            assert!(
                matches!(
                    simplified,
                    BoundExpr::Cmp(CmpOp::Gt, _, ref lit)
                        if matches!(lit.as_ref(), BoundExpr::Literal(Value::Text(s)) if s.is_empty())
                ),
                "expected s > '', got {simplified}"
            );
        }
        let b_ne = simplify_expr(BoundExpr::Cmp(
            CmpOp::Ne,
            Box::new(BoundExpr::Column(ColumnId::new(1), DataType::Bytes)),
            Box::new(BoundExpr::Literal(Value::Bytes(vec![].into()))),
        ));
        assert!(
            matches!(b_ne, BoundExpr::Cmp(CmpOp::Gt, _, _)),
            "expected b > b'', got {b_ne}"
        );
        let _ = def;
    }
}
