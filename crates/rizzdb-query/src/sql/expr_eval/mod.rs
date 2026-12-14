//! SQL expression evaluator: arithmetic (`+`, `-`, `*`, `/`, unary `-`),
//! `CASE [operand] WHEN ... THEN ... [ELSE ...] END`, scalar functions (`COALESCE`, `NULLIF`,
//! `ABS`, `LOWER`, `UPPER`, `LENGTH`, `TRIM`, `SUBSTR`), and `SELECT` without `FROM`.

use std::cmp::Ordering;
use std::collections::HashSet;

use rizzdb_core::{DataType, Error, Result, Value};

use crate::AggFunc;
use crate::reader::Reader;

use super::parser::{ColRef, OrderTarget, SelectItem, SelectStmt, SqlArithOp, SqlExpr};

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

pub(super) fn value_data_type(v: &Value) -> Option<DataType> {
    crate::ast::BoundExpr::Literal(v.clone()).data_type()
}

pub(super) use rizzdb_core::SqlSetKey as SqlSetValue;

/// One aggregate call collected for evaluation by `expr_eval` / `fts_pushdown`.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum AggSpec {
    Std(AggFunc, Option<SqlExpr>),
    StringAgg {
        expr: SqlExpr,
        delim: SqlExpr,
        distinct: bool,
    },
}

impl AggSpec {
    pub(super) fn matches_string_agg(&self, name: &str, args: &[SqlExpr]) -> bool {
        match self {
            Self::StringAgg {
                expr,
                delim,
                distinct,
            } => {
                let want_name = if *distinct {
                    "STRING_AGG_DISTINCT"
                } else {
                    "STRING_AGG"
                };
                name == want_name && args.len() == 2 && args[0] == *expr && args[1] == *delim
            }
            Self::Std(..) => false,
        }
    }
}

/// Type-checked SQL comparison (`NULL` propagates as `Ok(None)`, incompatible types return
/// `Error::InvalidQuery` instead of panicking in `Value::sql_cmp`, and mixed-scale `Decimal`s
/// compare exactly via 128-bit rescaling; ADR-0026).
fn safe_sql_cmp(a: &Value, b: &Value) -> Result<Option<Ordering>> {
    a.sql_cmp_mixed(b)
}

/// Returns `true` if `expr` uses computed expression constructs (`BinOp`, `Neg`, `Case`, `Func`,
/// `Cast`, non-column `InSet`, or an aggregate over a non-column expression).
pub(crate) fn expr_needs_row_eval(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::BinOp(..)
        | SqlExpr::Neg(_)
        | SqlExpr::Case { .. }
        | SqlExpr::Func { .. }
        | SqlExpr::Cast { .. } => true,
        SqlExpr::InSet { expr, .. } => !matches!(expr.as_ref(), SqlExpr::Column(_)),
        SqlExpr::Agg { arg, .. } => arg
            .as_deref()
            .is_some_and(|a| !matches!(a, SqlExpr::Column(_))),
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
        SqlExpr::Cmp(_, a, b) | SqlExpr::And(a, b) | SqlExpr::Or(a, b) => {
            expr_needs_row_eval(a) || expr_needs_row_eval(b)
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) => expr_needs_row_eval(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_needs_row_eval(expr) || expr_needs_row_eval(pattern)
        }
    }
}

pub(super) fn expr_contains_agg(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Agg { .. } => true,
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => expr_contains_agg(a) || expr_contains_agg(b),
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_contains_agg(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_contains_agg(expr) || expr_contains_agg(pattern)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_contains_agg)
                || branches
                    .iter()
                    .any(|(w, t)| expr_contains_agg(w) || expr_contains_agg(t))
                || else_expr.as_deref().is_some_and(expr_contains_agg)
        }
        SqlExpr::Func { name, args } => {
            name == "STRING_AGG"
                || name == "STRING_AGG_DISTINCT"
                || args.iter().any(expr_contains_agg)
        }
    }
}

/// Returns `true` if `select` requires the expression evaluator instead of the plain
/// `LogicalPlan` fast path.
pub(crate) fn select_needs_expr_eval(select: &SelectStmt) -> bool {
    select.from.is_none()
        || select
            .items
            .iter()
            .any(|it| matches!(it, SelectItem::Expr { .. }))
        || select
            .group_by
            .iter()
            .any(|g| !matches!(g, SqlExpr::Column(_)))
        || select.filter.as_ref().is_some_and(expr_needs_row_eval)
        || select.having.as_ref().is_some_and(expr_needs_row_eval)
        || select
            .joins
            .iter()
            .any(|j| j.on.as_ref().is_some_and(expr_needs_row_eval))
        || select
            .order_by
            .iter()
            .any(|o| matches!(o.target, OrderTarget::Expr(_)))
}

pub(super) fn collect_aggs(expr: &SqlExpr, out: &mut Vec<AggSpec>) -> Result<()> {
    match expr {
        SqlExpr::Agg { func, arg } => {
            if arg.as_deref().is_some_and(expr_contains_agg) {
                return Err(invalid("nested aggregate functions are not allowed"));
            }
            let key = AggSpec::Std(*func, arg.as_deref().cloned());
            if !out.contains(&key) {
                out.push(key);
            }
        }
        SqlExpr::Func { name, args } if name == "STRING_AGG" || name == "STRING_AGG_DISTINCT" => {
            if args.len() != 2 {
                return Err(invalid("STRING_AGG requires 2 arguments"));
            }
            if args.iter().any(expr_contains_agg) {
                return Err(invalid("nested aggregate functions are not allowed"));
            }
            let key = AggSpec::StringAgg {
                expr: args[0].clone(),
                delim: args[1].clone(),
                distinct: name == "STRING_AGG_DISTINCT",
            };
            if !out.contains(&key) {
                out.push(key);
            }
        }
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {}
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_aggs(a, out)?;
            collect_aggs(b, out)?;
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            collect_aggs(a, out)?;
        }
        SqlExpr::Like { expr, pattern, .. } => {
            collect_aggs(expr, out)?;
            collect_aggs(pattern, out)?;
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_aggs(op, out)?;
            }
            for (w, t) in branches {
                collect_aggs(w, out)?;
                collect_aggs(t, out)?;
            }
            if let Some(el) = else_expr {
                collect_aggs(el, out)?;
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                collect_aggs(a, out)?;
            }
        }
    }
    Ok(())
}

thread_local! {
    /// Statement-scoped UTC wall-clock timestamp in microseconds since Unix epoch so
    /// `CURRENT_TIMESTAMP` / `NOW()` / `CURRENT_DATE` are consistent across all rows of a
    /// single SQL statement.
    static STMT_NOW_MICROS: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// Captures a consistent UTC timestamp for the duration of one SQL statement.
pub(super) struct StatementClockGuard {
    prev: Option<i64>,
}

impl StatementClockGuard {
    pub(super) fn enter() -> Self {
        let prev = STMT_NOW_MICROS.with(|c| c.replace(Some(system_utc_micros())));
        Self { prev }
    }
}

impl Drop for StatementClockGuard {
    fn drop(&mut self) {
        STMT_NOW_MICROS.with(|c| c.set(self.prev));
    }
}

/// Reads wall-clock UTC microseconds strictly for SQL `CURRENT_TIMESTAMP` / `NOW()` /
/// `CURRENT_DATE` (never used for engine scheduling, durability, or liveness; ADR-0017).
#[allow(clippy::disallowed_methods)]
fn system_utc_micros() -> i64 {
    let dur = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_micros()).unwrap_or(i64::MAX)
}

fn current_stmt_utc_micros() -> i64 {
    STMT_NOW_MICROS
        .with(|c| c.get())
        .unwrap_or_else(system_utc_micros)
}

/// Evaluates a `SqlArithOp` on two runtime values with `Decimal`, `Int64`, and `Float64` support,
/// numeric promotion (`Int64 -> Decimal -> Float64`), checked overflow/divide-by-zero, and SQL
/// `NULL` propagation (`ADR-0026`).
pub(crate) fn eval_arith(op: SqlArithOp, lhs: Value, rhs: Value) -> Result<Value> {
    let num_op = match op {
        SqlArithOp::Add => rizzdb_core::NumericOp::Add,
        SqlArithOp::Sub => rizzdb_core::NumericOp::Sub,
        SqlArithOp::Mul => rizzdb_core::NumericOp::Mul,
        SqlArithOp::Div => rizzdb_core::NumericOp::Div,
        SqlArithOp::Mod => rizzdb_core::NumericOp::Rem,
    };
    Value::eval_numeric_arith(num_op, lhs, rhs)
}

/// Validates that a `WHERE`, `HAVING`, or searched `CASE WHEN` predicate evaluated to a SQL
/// boolean (`Bool` or `NULL`), rejecting integers/strings/other non-boolean values instead of
/// silently treating them as `false`.
pub(super) fn expect_bool_condition(val: Value, clause: &str) -> Result<bool> {
    match val {
        Value::Bool(b) => Ok(b),
        Value::Null => Ok(false),
        other => Err(invalid(format!(
            "{clause} condition must be boolean, found {:?}",
            value_data_type(&other)
        ))),
    }
}

/// Evaluates a `SqlExpr` against a single row using caller-supplied column and aggregate resolvers.
pub(crate) fn eval_sql_expr(
    expr: &SqlExpr,
    resolve_col: &dyn Fn(&ColRef) -> Result<Value>,
    resolve_agg: &dyn Fn(AggFunc, Option<&SqlExpr>) -> Result<Value>,
) -> Result<Value> {
    eval_sql_expr_with(expr, resolve_col, resolve_agg, &|_| None)
}

pub(super) fn eval_sql_expr_with(
    expr: &SqlExpr,
    resolve_col: &dyn Fn(&ColRef) -> Result<Value>,
    resolve_agg: &dyn Fn(AggFunc, Option<&SqlExpr>) -> Result<Value>,
    resolve_group: &dyn Fn(&SqlExpr) -> Option<Value>,
) -> Result<Value> {
    crate::budget::check_cancel()?;
    if let Some(gv) = resolve_group(expr) {
        return Ok(gv);
    }
    match expr {
        SqlExpr::Column(c) => resolve_col(c),
        SqlExpr::Agg { func, arg } => resolve_agg(*func, arg.as_deref()),
        SqlExpr::Literal(v) => Ok(v.clone()),
        SqlExpr::Param(idx) => Err(invalid(format!(
            "unbound parameter ${idx}; execute via PreparedSql with params"
        ))),
        SqlExpr::BinOp(op, a, b) => {
            let lv = eval_sql_expr_with(a, resolve_col, resolve_agg, resolve_group)?;
            let rv = eval_sql_expr_with(b, resolve_col, resolve_agg, resolve_group)?;
            eval_arith(*op, lv, rv)
        }
        SqlExpr::Neg(a) => match eval_sql_expr_with(a, resolve_col, resolve_agg, resolve_group)? {
            Value::Null => Ok(Value::Null),
            Value::Int64(x) => x
                .checked_neg()
                .map(Value::Int64)
                .ok_or(Error::NumericOverflow),
            Value::Float64(f) => Ok(Value::float(-f.get())),
            other => {
                if let Some(res) = other.try_neg_decimal() {
                    return res;
                }
                Err(invalid(format!(
                    "unary '-' requires numeric operand, found {:?}",
                    value_data_type(&other)
                )))
            }
        },
        SqlExpr::Cmp(op, a, b) => {
            let lv = eval_sql_expr_with(a, resolve_col, resolve_agg, resolve_group)?;
            let rv = eval_sql_expr_with(b, resolve_col, resolve_agg, resolve_group)?;
            if (matches!(lv, Value::Json(_)) || matches!(rv, Value::Json(_)))
                && !matches!(op, crate::CmpOp::Eq | crate::CmpOp::Ne)
            {
                return Err(invalid("Json supports only = and <>"));
            }
            Ok(match safe_sql_cmp(&lv, &rv)? {
                None => Value::Null,
                Some(ord) => Value::Bool(op.holds(ord)),
            })
        }
        SqlExpr::And(a, b) => {
            let lv = eval_sql_expr_with(a, resolve_col, resolve_agg, resolve_group)?;
            if lv == Value::Bool(false) {
                return Ok(Value::Bool(false));
            }
            if !matches!(lv, Value::Bool(true) | Value::Null) {
                return Err(invalid("AND needs boolean operands"));
            }
            let rv = eval_sql_expr_with(b, resolve_col, resolve_agg, resolve_group)?;
            Ok(match (lv, rv) {
                (_, Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("AND needs boolean operands")),
            })
        }
        SqlExpr::Or(a, b) => {
            let lv = eval_sql_expr_with(a, resolve_col, resolve_agg, resolve_group)?;
            if lv == Value::Bool(true) {
                return Ok(Value::Bool(true));
            }
            if !matches!(lv, Value::Bool(false) | Value::Null) {
                return Err(invalid("OR needs boolean operands"));
            }
            let rv = eval_sql_expr_with(b, resolve_col, resolve_agg, resolve_group)?;
            Ok(match (lv, rv) {
                (_, Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("OR needs boolean operands")),
            })
        }
        SqlExpr::Not(a) => match eval_sql_expr_with(a, resolve_col, resolve_agg, resolve_group)? {
            Value::Bool(b) => Ok(Value::Bool(!b)),
            Value::Null => Ok(Value::Null),
            _ => Err(invalid("NOT needs a boolean operand")),
        },
        SqlExpr::IsNull(a) => {
            let v = eval_sql_expr_with(a, resolve_col, resolve_agg, resolve_group)?;
            Ok(Value::Bool(v == Value::Null))
        }
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let s = eval_sql_expr_with(expr, resolve_col, resolve_agg, resolve_group)?;
            let p = eval_sql_expr_with(pattern, resolve_col, resolve_agg, resolve_group)?;
            for (side, val) in [("LIKE subject", &s), ("LIKE pattern", &p)] {
                if let Some(dt) = value_data_type(val)
                    && dt != DataType::Text
                {
                    return Err(invalid(format!("{side} requires Text, found {dt:?}")));
                }
            }
            match (&s, &p) {
                (Value::Text(s), Value::Text(p)) => {
                    let pat = rizzdb_core::LikePattern::new(p);
                    let m = pat.matches_with_cancel(s, &mut crate::budget::check_cancel)?;
                    Ok(Value::Bool(m ^ *negated))
                }
                _ => Ok(Value::Null),
            }
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op_expr) = operand {
                let ov = eval_sql_expr_with(op_expr, resolve_col, resolve_agg, resolve_group)?;
                if ov != Value::Null {
                    for (when_expr, then_expr) in branches {
                        let wv =
                            eval_sql_expr_with(when_expr, resolve_col, resolve_agg, resolve_group)?;
                        if safe_sql_cmp(&ov, &wv)? == Some(Ordering::Equal) {
                            return eval_sql_expr_with(
                                then_expr,
                                resolve_col,
                                resolve_agg,
                                resolve_group,
                            );
                        }
                    }
                }
            } else {
                for (when_expr, then_expr) in branches {
                    let cond =
                        eval_sql_expr_with(when_expr, resolve_col, resolve_agg, resolve_group)?;
                    if expect_bool_condition(cond, "CASE WHEN")? {
                        return eval_sql_expr_with(
                            then_expr,
                            resolve_col,
                            resolve_agg,
                            resolve_group,
                        );
                    }
                }
            }
            match else_expr {
                Some(el) => eval_sql_expr_with(el, resolve_col, resolve_agg, resolve_group),
                None => Ok(Value::Null),
            }
        }
        SqlExpr::Func { name, args } => {
            eval_scalar_func(name, args, resolve_col, resolve_agg, resolve_group)
        }
        SqlExpr::Cast { expr, target } => {
            let v = eval_sql_expr_with(expr, resolve_col, resolve_agg, resolve_group)?;
            eval_cast_target(v, target)
        }
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => {
            let lv = eval_sql_expr_with(expr, resolve_col, resolve_agg, resolve_group)?;
            values.eval(&lv, *negated)
        }
        SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {
            Err(invalid("unmaterialized subquery in expression evaluation"))
        }
    }
}

#[inline(never)]
fn eval_cast_target(v: Value, target: &rizzdb_core::CastTarget) -> Result<Value> {
    let mut guard = crate::budget::BudgetGuard::new();
    let metered = guard.metered();
    let mut cancel = || crate::budget::check_cancel();
    let mut reserve = |bytes: usize| {
        if metered {
            guard.reserve(bytes)
        } else {
            Ok(())
        }
    };
    let mut ctx =
        rizzdb_core::CastContext::with_hooks(MAX_SCALAR_STRING_BYTES, &mut cancel, &mut reserve);
    rizzdb_core::CastRegistry::cast(v, target, &mut ctx)
}

pub(super) mod agg;
mod funcs;
mod scan;

pub(super) use agg::{
    ExprAggState, build_agg_base_cols, exec_agg_widening, expand_group_by_aliases, finish_agg_rows,
    group_expr_matches,
};
pub(super) use funcs::{
    MAX_SCALAR_STRING_BYTES, eval_scalar_func, eval_strict_scalar_func, format_pg_array_values,
};
pub(super) use scan::{
    apply_post_ops_with_keys, build_scan_schema, cmp_order_val, col_ref_matches, collect_expr_cols,
    eval_row_order_keys, infer_empty_meta, reconcile_result_columns, reconcile_sort_keys,
    resolve_col_in_meta, rows_to_result_set, select_item_name, split_pushable_filter,
    validate_distinct_order_by,
};
pub(crate) use scan::{
    exec_select_with_exprs, select_has_non_coercible_mixed_cmp, try_stream_select_with_exprs,
};

/// Statically infers the SQL [`DataType`] of `expr` using column and scalar-subquery resolvers
/// via the unified SQL IR typing helpers (`ADR-0062`).
pub(super) fn infer_expr_static_dt(
    expr: &SqlExpr,
    col_dt: &impl Fn(&ColRef) -> Option<DataType>,
    subq_dt: &impl Fn(&SelectStmt) -> Option<DataType>,
) -> Option<DataType> {
    infer_expr_type_with(expr, col_dt, subq_dt).as_data_type()
}

fn infer_expr_type_with(
    expr: &SqlExpr,
    col_dt: &impl Fn(&ColRef) -> Option<DataType>,
    subq_dt: &impl Fn(&SelectStmt) -> Option<DataType>,
) -> rizzdb_sql::ExprType {
    use rizzdb_sql::{ExprType, TypedExpr};
    let mut cols: Vec<(String, DataType)> = Vec::new();
    let mut quals: Vec<String> = Vec::new();
    let mut seen: Vec<ColRef> = Vec::new();
    collect_expr_cols(expr, &mut seen);
    for c in seen {
        if let Some(dt) = col_dt(&c) {
            cols.push((c.column, dt));
            quals.push(c.table.unwrap_or_default());
        }
    }
    let bound = rizzdb_sql::bind_expr_in_meta_permissive(expr, &cols, &quals, &mut []);
    let coerced = rizzdb_sql::TypeCoercer::coerce_expr(bound);
    if let TypedExpr::ScalarSubquery { subquery, .. } = &coerced {
        return subq_dt(&subquery.original).map_or(ExprType::Unknown, ExprType::Known);
    }
    coerced.expr_type()
}

/// Resolves mixed-type `CASE`/`COALESCE`/`GREATEST`/`LEAST` expressions (`Int64`+`Decimal`,
/// `Int64`/`Decimal`+`Float64`, `Date`+`Timestamp`) via the single [`rizzdb_sql::TypeCoercer`]
/// pass (`ADR-0062`), so `DESCRIBE`, arithmetic (`/`), `JOIN ON`, `GROUP BY`, `SELECT DISTINCT`,
/// vectorized evaluation, and row evaluation all observe identical typed expressions.
pub(super) fn unify_float_branch_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Option<SelectStmt> {
    if !rizzdb_sql::select_has_coercion_candidate(select) {
        return None;
    }
    let schema = if select.from.is_some() {
        build_scan_schema(reader, select).unwrap_or_default()
    } else {
        Vec::new()
    };
    let quals: Vec<String> = schema.iter().map(|(q, _, _)| q.clone()).collect();
    let meta: Vec<(String, DataType)> = schema.into_iter().map(|(_, n, dt)| (n, dt)).collect();
    rizzdb_sql::coerce_select_branches_in_meta(&super::ReaderCatalog(reader), select, &meta, &quals)
}

/// Evaluates a bound and type-coerced [`rizzdb_sql::TypedExpr`] against a row tuple and optional
/// outer correlated row stack using integer [`rizzdb_sql::SlotId`] indexing (zero post-bind string
/// column lookups; `ADR-0062`).
#[allow(dead_code)]
pub(super) fn eval_typed_expr(
    expr: &rizzdb_sql::TypedExpr,
    row: &[Value],
    outer_rows: &[&[Value]],
) -> Result<Value> {
    use rizzdb_sql::TypedExpr;
    crate::budget::check_cancel()?;
    match expr {
        TypedExpr::Column(b) => {
            let src = if b.depth == 0 {
                row
            } else {
                outer_rows
                    .get(usize::from(b.depth - 1))
                    .copied()
                    .ok_or_else(|| {
                        invalid(format!(
                            "correlated outer scope depth {} out of bounds",
                            b.depth
                        ))
                    })?
            };
            src.get(b.slot.0).cloned().ok_or_else(|| {
                invalid(format!(
                    "bound column slot {} out of bounds (row len {})",
                    b.slot.0,
                    src.len()
                ))
            })
        }
        TypedExpr::UnresolvedColumn(c) => Err(Error::UnknownColumnName {
            name: c.column.clone(),
        }),
        TypedExpr::Literal(v, _) => Ok(v.clone()),
        TypedExpr::Param { index, .. } => Err(invalid(format!(
            "unbound parameter ${index}; execute via PreparedSql with params"
        ))),
        TypedExpr::Cast { expr, target } => {
            let v = eval_typed_expr(expr, row, outer_rows)?;
            eval_cast_target(v, target)
        }
        TypedExpr::Neg { expr, .. } => match eval_typed_expr(expr, row, outer_rows)? {
            Value::Null => Ok(Value::Null),
            Value::Int64(x) => x
                .checked_neg()
                .map(Value::Int64)
                .ok_or(Error::NumericOverflow),
            Value::Float64(f) => Ok(Value::float(-f.get())),
            other => {
                if let Some(res) = other.try_neg_decimal() {
                    return res;
                }
                Err(invalid(format!(
                    "unary '-' requires numeric operand, found {:?}",
                    value_data_type(&other)
                )))
            }
        },
        TypedExpr::BinOp { op, lhs, rhs, .. } => {
            let lv = eval_typed_expr(lhs, row, outer_rows)?;
            let rv = eval_typed_expr(rhs, row, outer_rows)?;
            eval_arith(*op, lv, rv)
        }
        TypedExpr::Cmp { op, lhs, rhs } => {
            let lv = eval_typed_expr(lhs, row, outer_rows)?;
            let rv = eval_typed_expr(rhs, row, outer_rows)?;
            if (matches!(lv, Value::Json(_)) || matches!(rv, Value::Json(_)))
                && !matches!(op, crate::CmpOp::Eq | crate::CmpOp::Ne)
            {
                return Err(invalid("Json supports only = and <>"));
            }
            Ok(match safe_sql_cmp(&lv, &rv)? {
                None => Value::Null,
                Some(ord) => Value::Bool(op.holds(ord)),
            })
        }
        TypedExpr::And(a, b) => {
            let lv = eval_typed_expr(a, row, outer_rows)?;
            if lv == Value::Bool(false) {
                return Ok(Value::Bool(false));
            }
            if !matches!(lv, Value::Bool(true) | Value::Null) {
                return Err(invalid("AND needs boolean operands"));
            }
            let rv = eval_typed_expr(b, row, outer_rows)?;
            Ok(match (lv, rv) {
                (_, Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("AND needs boolean operands")),
            })
        }
        TypedExpr::Or(a, b) => {
            let lv = eval_typed_expr(a, row, outer_rows)?;
            if lv == Value::Bool(true) {
                return Ok(Value::Bool(true));
            }
            if !matches!(lv, Value::Bool(false) | Value::Null) {
                return Err(invalid("OR needs boolean operands"));
            }
            let rv = eval_typed_expr(b, row, outer_rows)?;
            Ok(match (lv, rv) {
                (_, Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("OR needs boolean operands")),
            })
        }
        TypedExpr::Not(a) => match eval_typed_expr(a, row, outer_rows)? {
            Value::Bool(b) => Ok(Value::Bool(!b)),
            Value::Null => Ok(Value::Null),
            _ => Err(invalid("NOT needs a boolean operand")),
        },
        TypedExpr::IsNull(a) => Ok(Value::Bool(
            eval_typed_expr(a, row, outer_rows)? == Value::Null,
        )),
        TypedExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let s = eval_typed_expr(expr, row, outer_rows)?;
            let p = eval_typed_expr(pattern, row, outer_rows)?;
            for (side, val) in [("LIKE subject", &s), ("LIKE pattern", &p)] {
                if let Some(dt) = value_data_type(val)
                    && dt != DataType::Text
                {
                    return Err(invalid(format!("{side} requires Text, found {dt:?}")));
                }
            }
            match (&s, &p) {
                (Value::Text(s), Value::Text(p)) => {
                    let pat = rizzdb_core::LikePattern::new(p);
                    let m = pat.matches_with_cancel(s, &mut crate::budget::check_cancel)?;
                    Ok(Value::Bool(m ^ *negated))
                }
                _ => Ok(Value::Null),
            }
        }
        TypedExpr::InSet {
            expr,
            values,
            negated,
        } => {
            let lv = eval_typed_expr(expr, row, outer_rows)?;
            values.eval(&lv, *negated)
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            if let Some(op_expr) = operand {
                let ov = eval_typed_expr(op_expr, row, outer_rows)?;
                if ov != Value::Null {
                    for (when_expr, then_expr) in branches {
                        let wv = eval_typed_expr(when_expr, row, outer_rows)?;
                        if safe_sql_cmp(&ov, &wv)? == Some(Ordering::Equal) {
                            return eval_typed_expr(then_expr, row, outer_rows);
                        }
                    }
                }
            } else {
                for (when_expr, then_expr) in branches {
                    let cond = eval_typed_expr(when_expr, row, outer_rows)?;
                    if expect_bool_condition(cond, "CASE WHEN")? {
                        return eval_typed_expr(then_expr, row, outer_rows);
                    }
                }
            }
            match else_expr {
                Some(el) => eval_typed_expr(el, row, outer_rows),
                None => Ok(Value::Null),
            }
        }
        TypedExpr::Func { name, args, .. } => {
            if name == "COALESCE" {
                if args.is_empty() {
                    return Err(invalid("COALESCE requires at least 1 argument"));
                }
                for a in args {
                    let v = eval_typed_expr(a, row, outer_rows)?;
                    if v != Value::Null {
                        return Ok(v);
                    }
                }
                return Ok(Value::Null);
            }
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval_typed_expr(a, row, outer_rows)?);
            }
            eval_strict_scalar_func(name, &vals)
        }
        TypedExpr::Agg { .. } => Err(invalid(
            "unexpected unlowered aggregate in typed expression",
        )),
        TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => Err(invalid(
            "unmaterialized subquery in typed expression evaluation",
        )),
    }
}

#[cfg(test)]
mod typed_ir_tests {
    use super::*;
    use rizzdb_sql::{
        BindMode, ColumnBinding, ExprType, ScopeId, SlotId, Statement, TypedExpr,
        bind_and_coerce_select, describe_stmt, parse_sql,
    };
    use std::sync::Arc;

    #[test]
    fn describe_binder_vec_expr_and_eval_typed_expr_agree_on_types_and_values() {
        let engine = rizzdb_txn::Engine::create(
            Arc::new(rizzdb_log::SimVfs::new(0x17A9)),
            rizzdb_txn::EngineConfig::default(),
        )
        .unwrap();
        super::super::execute_sql(
            &engine,
            "CREATE TABLE items (id INT PRIMARY KEY, weight FLOAT64, qty INT)",
        )
        .unwrap();
        super::super::execute_sql(
            &engine,
            "INSERT INTO items VALUES (1, 2.5, 4), (2, 1.5, 10)",
        )
        .unwrap();

        let sql = "SELECT CASE WHEN qty > 5 THEN id ELSE weight END AS mix, \
                   qty * 2 + 1 AS score FROM items";
        let stmt = parse_sql(sql).unwrap();
        let Statement::Select(sel) = &stmt else {
            panic!("expected SELECT");
        };
        let txn = engine.begin_read_only();
        let catalog = super::super::ReaderCatalog(&txn);
        let desc = describe_stmt(&catalog, &stmt, 0).unwrap();
        let mut params = [];
        let bound = bind_and_coerce_select(&catalog, sel, BindMode::Strict, &mut params).unwrap();
        assert_eq!(
            desc.columns.as_deref(),
            Some(bound.output_schema.as_slice())
        );
        assert_eq!(
            bound.output_schema[0],
            ("mix".to_owned(), DataType::Float64)
        );
        assert_eq!(
            bound.output_schema[1],
            ("score".to_owned(), DataType::Int64)
        );

        // Vectorized compiler consumes the exact coerced TypedExpr via SlotId without string lookup.
        let compiled_score = super::super::vec_expr::compile_typed_expr(&bound.projections[1].expr)
            .expect("score must compile cleanly in vec_expr");
        assert_eq!(compiled_score.data_type(), DataType::Int64);

        // Row-level SlotId evaluator matches exact coerced types and values.
        let row0 = vec![Value::Int64(1), Value::float(2.5), Value::Int64(4)];
        let row1 = vec![Value::Int64(2), Value::float(1.5), Value::Int64(10)];
        assert_eq!(
            eval_typed_expr(&bound.projections[0].expr, &row0, &[]).unwrap(),
            Value::float(2.5)
        );
        assert_eq!(
            eval_typed_expr(&bound.projections[0].expr, &row1, &[]).unwrap(),
            Value::float(2.0)
        );
        assert_eq!(
            eval_typed_expr(&bound.projections[1].expr, &row1, &[]).unwrap(),
            Value::Int64(21)
        );

        // Correlated outer slot (`depth = 1`) resolves by integer coordinate with zero string lookup.
        let corr = TypedExpr::Cmp {
            op: rizzdb_core::ast::CmpOp::Eq,
            lhs: Box::new(TypedExpr::Column(ColumnBinding {
                scope: ScopeId(1),
                slot: SlotId(0),
                depth: 0,
                data_type: DataType::Int64,
            })),
            rhs: Box::new(TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(2),
                depth: 1,
                data_type: DataType::Int64,
            })),
        };
        assert_eq!(
            eval_typed_expr(&corr, &[Value::Int64(10)], &[&row1]).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            eval_typed_expr(&corr, &[Value::Int64(99)], &[&row1]).unwrap(),
            Value::Bool(false)
        );
        assert_eq!(corr.expr_type(), ExprType::Known(DataType::Bool));
    }
}
