//! SQL expression evaluator: arithmetic (`+`, `-`, `*`, `/`, unary `-`),
//! `CASE [operand] WHEN ... THEN ... [ELSE ...] END`, scalar functions (`COALESCE`, `NULLIF`,
//! `ABS`, `LOWER`, `UPPER`, `LENGTH`, `TRIM`, `SUBSTR`), and `SELECT` without `FROM`.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use rizzdb_core::ast::CmpOp;
use rizzdb_core::{
    Column, DataType, Error, Json, Result, ResultBatch, Value, json_extract_bool, json_extract_f64,
    json_extract_i64, json_extract_index_bool, json_extract_index_f64, json_extract_index_i64,
    json_extract_index_raw, json_extract_index_text, json_extract_raw, json_extract_text,
    json_field_raw, json_field_text,
};

use crate::reader::Reader;
use crate::{AggFunc, Order, ResultSet};

use super::parser::{
    ColRef, JoinClause, OrderItem, OrderTarget, SelectItem, SelectStmt, SqlArithOp, SqlExpr,
};

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

pub(super) fn value_data_type(v: &Value) -> Option<DataType> {
    crate::ast::BoundExpr::Literal(v.clone()).data_type()
}

/// Wrapper around [`Value`] providing canonical SQL set equality and hashing (`1 == 1.0 == 1.00`,
/// `-0.0 == 0.0`, `NULL == NULL` in set semantics; ADR-0026) for `GROUP BY` and `DISTINCT`
/// aggregate hash tables.
#[derive(Clone, Debug)]
pub(super) struct SqlSetValue(pub(super) Value);

impl PartialEq for SqlSetValue {
    fn eq(&self, other: &Self) -> bool {
        self.0.sql_set_eq(&other.0)
    }
}

impl Eq for SqlSetValue {}

impl std::hash::Hash for SqlSetValue {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.sql_set_hash(state);
    }
}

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
        SqlExpr::Cast {
            expr,
            data_type,
            bound,
        } => {
            let v = eval_sql_expr_with(expr, resolve_col, resolve_agg, resolve_group)?;
            let casted = eval_cast(v, *data_type)?;
            if let Some(b) = bound {
                b.enforce_cast(casted)
            } else {
                Ok(casted)
            }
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
fn eval_cast(v: Value, target: DataType) -> Result<Value> {
    if v == Value::Null {
        return Ok(Value::Null);
    }
    if let Some(res) = v.try_cast_special(target) {
        return res;
    }
    match target {
        DataType::Text => match v {
            Value::Text(s) => Ok(Value::Text(s)),
            other => match other.format_text() {
                Some(s) => Ok(Value::text(&s)),
                None => Err(invalid(format!(
                    "cannot CAST {:?} to Text",
                    value_data_type(&other)
                ))),
            },
        },
        DataType::Int64 => match v {
            Value::Int64(n) => Ok(Value::Int64(n)),
            Value::Bool(b) => Ok(Value::Int64(i64::from(b))),
            Value::Float64(f) => {
                let x = f.get();
                let r = x.round_ties_even();
                if !r.is_finite() || r < (i64::MIN as f64) || r >= 9_223_372_036_854_775_808.0 {
                    return Err(Error::NumericOverflow);
                }
                Ok(Value::Int64(r as i64))
            }
            Value::Text(s) => DataType::parse_pg_int(&s).map(Value::Int64),
            Value::Json(j) => match rizzdb_core::json::json_to_scalar(&j)? {
                Some(Value::Null) => Ok(Value::Null),
                Some(Value::Int64(n)) => Ok(Value::Int64(n)),
                Some(Value::Text(s)) => DataType::parse_pg_int(&s).map(Value::Int64),
                _ => Err(invalid(format!("cannot CAST JSON {} to INT", j.as_str()))),
            },
            other => Err(invalid(format!(
                "cannot CAST {:?} to INT",
                value_data_type(&other)
            ))),
        },
        DataType::Float64 => match v {
            Value::Float64(f) => Ok(Value::Float64(f)),
            Value::Int64(n) => Ok(Value::float(n as f64)),
            Value::Text(s) => DataType::parse_pg_float(&s).map(Value::float),
            Value::Json(j) => match rizzdb_core::json::json_to_scalar(&j)? {
                Some(Value::Null) => Ok(Value::Null),
                Some(Value::Int64(n)) => Ok(Value::float(n as f64)),
                Some(Value::Float64(f)) => Ok(Value::Float64(f)),
                Some(Value::Text(s)) => DataType::parse_pg_float(&s).map(Value::float),
                _ => Err(invalid(format!("cannot CAST JSON {} to FLOAT", j.as_str()))),
            },
            other => Err(invalid(format!(
                "cannot CAST {:?} to FLOAT",
                value_data_type(&other)
            ))),
        },
        DataType::Bool => match v {
            Value::Bool(b) => Ok(Value::Bool(b)),
            Value::Int64(n) => Ok(Value::Bool(n != 0)),
            Value::Text(s) => DataType::parse_pg_bool(&s).map(Value::Bool),
            Value::Json(j) => match rizzdb_core::json::json_to_scalar(&j)? {
                Some(Value::Null) => Ok(Value::Null),
                Some(Value::Bool(b)) => Ok(Value::Bool(b)),
                _ => Err(invalid(format!("cannot CAST JSON {} to BOOL", j.as_str()))),
            },
            other => Err(invalid(format!(
                "cannot CAST {:?} to BOOL",
                value_data_type(&other)
            ))),
        },
        DataType::Json => match v {
            Value::Json(j) => Ok(Value::Json(j)),
            Value::Text(s) => Ok(Value::Json(Json::parse(&s)?)),
            Value::Int64(n) => Ok(Value::Json(Json::parse(&n.to_string())?)),
            Value::Float64(f) => Ok(Value::Json(Json::parse(&f.get().to_string())?)),
            Value::Bool(b) => Ok(Value::Json(Json::parse(if b { "true" } else { "false" })?)),
            other => Err(invalid(format!(
                "cannot CAST {:?} to JSON",
                value_data_type(&other)
            ))),
        },
        DataType::Bytes => match v {
            Value::Bytes(b) => Ok(Value::Bytes(b)),
            Value::Text(s) => DataType::parse_pg_bytea(&s),
            other => Err(invalid(format!(
                "cannot CAST {:?} to BLOB",
                value_data_type(&other)
            ))),
        },
        other_ty => match v {
            Value::Text(s) => other_ty.parse_assignment_value(s.trim()),
            other if other_ty.admits(&other) => Ok(other),
            other => Err(invalid(format!(
                "cannot CAST {:?} to {other_ty:?}",
                value_data_type(&other)
            ))),
        },
    }
}

/// Evaluates scalar functions while keeping the recursive stack frame small: short-circuit
/// functions (`COALESCE`) evaluate lazily, while all strict functions evaluate their arguments
/// first and dispatch into the non-recursive `#[inline(never)]` `eval_strict_scalar_func`.
#[inline(never)]
fn eval_scalar_func(
    name: &str,
    args: &[SqlExpr],
    resolve_col: &dyn Fn(&ColRef) -> Result<Value>,
    resolve_agg: &dyn Fn(AggFunc, Option<&SqlExpr>) -> Result<Value>,
    resolve_group: &dyn Fn(&SqlExpr) -> Option<Value>,
) -> Result<Value> {
    if name == "COALESCE" {
        if args.is_empty() {
            return Err(invalid("COALESCE requires at least 1 argument"));
        }
        for a in args {
            let v = eval_sql_expr_with(a, resolve_col, resolve_agg, resolve_group)?;
            if v != Value::Null {
                return Ok(v);
            }
        }
        return Ok(Value::Null);
    }
    if name == "PG_CAST_ARRAY" || name == "PG_CAST_ARRAY_NUMERIC" {
        let is_bare_numeric = name == "PG_CAST_ARRAY_NUMERIC";
        let (target_dt, target_bound) = if is_bare_numeric {
            if args.len() != 1 {
                return Err(invalid("CAST to NUMERIC[] requires 1 argument"));
            }
            (DataType::Text, None)
        } else {
            if args.len() != 2 {
                return Err(invalid("array CAST requires 2 operands"));
            }
            let SqlExpr::Cast {
                data_type, bound, ..
            } = &args[1]
            else {
                return Err(invalid("array CAST missing target element type"));
            };
            (*data_type, *bound)
        };
        let v = eval_sql_expr_with(&args[0], resolve_col, resolve_agg, resolve_group)?;
        return eval_pg_cast_array(v, target_dt, target_bound, is_bare_numeric);
    }
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        vals.push(eval_sql_expr_with(
            a,
            resolve_col,
            resolve_agg,
            resolve_group,
        )?);
    }
    eval_strict_scalar_func(name, &vals)
}

fn eval_pg_cast_array(
    v: Value,
    target_dt: DataType,
    target_bound: Option<rizzdb_core::ColumnTypeBound>,
    is_bare_numeric: bool,
) -> Result<Value> {
    if v == Value::Null {
        return Ok(Value::Null);
    }
    let raw = match v {
        Value::Text(s) => s,
        other => {
            return Err(invalid(format!(
                "cannot CAST {:?} to array",
                value_data_type(&other)
            )));
        }
    };
    let (elems, _parse_guard) = parse_pg_array(&raw)?;
    let mut out = String::from("{");
    let mut guard = crate::budget::BudgetGuard::new();
    for (idx, elem) in elems.into_iter().enumerate() {
        crate::budget::check_cancel()?;
        let piece = match elem {
            None => "NULL".to_owned(),
            Some(s) => {
                let casted = if is_bare_numeric {
                    Value::text(&s).cast_unbounded_numeric()?
                } else {
                    let c = eval_cast(Value::text(&s), target_dt)?;
                    if let Some(b) = target_bound {
                        b.enforce_cast(c)?
                    } else {
                        c
                    }
                };
                match casted {
                    Value::Null => "NULL".to_owned(),
                    Value::Text(ts) => format_pg_array_element(Some(&ts)),
                    other => {
                        format_pg_array_element(Some(&other.format_text().unwrap_or_default()))
                    }
                }
            }
        };
        let added = piece.len().saturating_add(usize::from(idx > 0));
        let projected = out.len().saturating_add(added).saturating_add(1);
        if projected > MAX_SCALAR_STRING_BYTES {
            return Err(invalid(format!(
                "ARRAY result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
            )));
        }
        guard.reserve(added)?;
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&piece);
    }
    out.push('}');
    Ok(Value::text(&out))
}

#[inline(never)]
fn eval_strict_scalar_func(name: &str, args: &[Value]) -> Result<Value> {
    let eval = |v: &Value| -> Result<Value> { Ok(v.clone()) };
    match name {
        "NULLIF" => {
            if args.len() != 2 {
                return Err(invalid("NULLIF requires exactly 2 arguments"));
            }
            let a = eval(&args[0])?;
            let b = eval(&args[1])?;
            if safe_sql_cmp(&a, &b)? == Some(Ordering::Equal) {
                Ok(Value::Null)
            } else {
                Ok(a)
            }
        }
        "ABS" => {
            if args.len() != 1 {
                return Err(invalid("ABS requires exactly 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                Value::Int64(x) => x
                    .checked_abs()
                    .map(Value::Int64)
                    .ok_or_else(|| invalid("ABS integer overflow")),
                Value::Float64(f) => Ok(Value::float(f.get().abs())),
                other => {
                    if let Some(res) = other.try_abs_decimal() {
                        return res;
                    }
                    Err(invalid(format!(
                        "ABS requires numeric argument, found {:?}",
                        value_data_type(&other)
                    )))
                }
            }
        }
        "LOWER" | "UPPER" => {
            if args.len() != 1 {
                return Err(invalid(format!("{name} requires exactly 1 argument")));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => {
                    let _guard = reserve_scalar_bytes(s.len())?;
                    let out = match name {
                        "LOWER" => s.to_lowercase(),
                        _ => s.to_uppercase(),
                    };
                    Ok(Value::text(&out))
                }
                other => Err(invalid(format!(
                    "{name} requires Text argument, found {:?}",
                    value_data_type(&other)
                ))),
            }
        }
        "TRIM" | "LTRIM" | "RTRIM" | "BTRIM" => {
            if args.len() != 1 && args.len() != 2 {
                return Err(invalid(format!("{name} requires 1 or 2 arguments")));
            }
            let src = eval(&args[0])?;
            let chars = if args.len() == 2 {
                Some(eval(&args[1])?)
            } else {
                None
            };
            if src == Value::Null || matches!(chars, Some(Value::Null)) {
                return Ok(Value::Null);
            }
            let Value::Text(s) = src else {
                return Err(invalid(format!(
                    "{name} first argument must be Text, found {:?}",
                    value_data_type(&src)
                )));
            };
            let set_str: &str = match &chars {
                None => " ",
                Some(Value::Text(c)) => c.as_ref(),
                Some(other) => {
                    return Err(invalid(format!(
                        "{name} second argument must be Text, found {:?}",
                        value_data_type(other)
                    )));
                }
            };
            let mut ascii_mask = 0u128;
            let mut non_ascii: std::collections::HashSet<char> = std::collections::HashSet::new();
            let mut set_guard = crate::budget::BudgetGuard::new();
            for (idx, ch) in set_str.chars().enumerate() {
                if (idx & 0x3ff) == 0 {
                    crate::budget::check_cancel()?;
                }
                let code = ch as u32;
                if code < 128 {
                    ascii_mask |= 1u128 << code;
                } else if non_ascii.insert(ch) && crate::budget::metered() {
                    set_guard.reserve(std::mem::size_of::<char>() + 24)?;
                }
            }
            let in_set = |ch: char| -> bool {
                let code = ch as u32;
                if code < 128 {
                    (ascii_mask & (1u128 << code)) != 0
                } else {
                    non_ascii.contains(&ch)
                }
            };
            let mut start = 0usize;
            let mut end = s.len();
            if name == "LTRIM" || name == "BTRIM" || name == "TRIM" {
                start = s.len();
                for (step, (byte_idx, ch)) in s.char_indices().enumerate() {
                    if (step & 0x3ff) == 0 {
                        crate::budget::check_cancel()?;
                    }
                    if !in_set(ch) {
                        start = byte_idx;
                        break;
                    }
                }
            }
            if (name == "RTRIM" || name == "BTRIM" || name == "TRIM") && start < end {
                let tail = &s[start..end];
                let mut rel_end = 0usize;
                for (step, (byte_idx, ch)) in tail.char_indices().rev().enumerate() {
                    if (step & 0x3ff) == 0 {
                        crate::budget::check_cancel()?;
                    }
                    if !in_set(ch) {
                        rel_end = byte_idx + ch.len_utf8();
                        break;
                    }
                }
                end = start + rel_end;
            }
            Ok(Value::text(&s[start..end]))
        }
        "POSITION" => {
            if args.len() != 2 {
                return Err(invalid("POSITION requires 2 arguments"));
            }
            let sub = eval(&args[0])?;
            let hay = eval(&args[1])?;
            if sub == Value::Null || hay == Value::Null {
                return Ok(Value::Null);
            }
            let (Value::Text(needle), Value::Text(haystack)) = (sub, hay) else {
                return Err(invalid("POSITION requires Text arguments"));
            };
            let pos = if needle.is_empty() {
                1
            } else {
                match haystack.find(needle.as_ref()) {
                    Some(byte_idx) => haystack[..byte_idx].chars().count() as i64 + 1,
                    None => 0,
                }
            };
            Ok(Value::Int64(pos))
        }
        "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM" => {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires 2 arguments")));
            }
            let a = eval(&args[0])?;
            let b = eval(&args[1])?;
            let distinct = match (&a, &b) {
                (Value::Null, Value::Null) => false,
                (Value::Null, _) | (_, Value::Null) => true,
                _ => safe_sql_cmp(&a, &b)? != Some(Ordering::Equal),
            };
            Ok(Value::Bool(if name == "IS_NOT_DISTINCT_FROM" {
                !distinct
            } else {
                distinct
            }))
        }
        "PG_IS_TRUE" | "PG_IS_NOT_TRUE" | "PG_IS_FALSE" | "PG_IS_NOT_FALSE" => {
            if args.len() != 1 {
                return Err(invalid(format!("{name} requires 1 argument")));
            }
            let v = eval(&args[0])?;
            let res = match v {
                Value::Bool(b) => match name {
                    "PG_IS_TRUE" => b,
                    "PG_IS_NOT_TRUE" => !b,
                    "PG_IS_FALSE" => !b,
                    _ => b,
                },
                Value::Null => matches!(name, "PG_IS_NOT_TRUE" | "PG_IS_NOT_FALSE"),
                other => {
                    return Err(invalid(format!(
                        "IS TRUE/FALSE requires Bool operand, found {:?}",
                        value_data_type(&other)
                    )));
                }
            };
            Ok(Value::Bool(res))
        }
        "PG_BETWEEN" => {
            if args.len() != 3 {
                return Err(invalid("BETWEEN requires 3 operands"));
            }
            let v = eval(&args[0])?;
            let lo = eval(&args[1])?;
            let hi = eval(&args[2])?;
            let ge = if v == Value::Null || lo == Value::Null {
                None
            } else {
                Some(matches!(
                    safe_sql_cmp(&v, &lo)?,
                    Some(Ordering::Greater | Ordering::Equal)
                ))
            };
            let le = if v == Value::Null || hi == Value::Null {
                None
            } else {
                Some(matches!(
                    safe_sql_cmp(&v, &hi)?,
                    Some(Ordering::Less | Ordering::Equal)
                ))
            };
            Ok(match (ge, le) {
                (Some(false), _) | (_, Some(false)) => Value::Bool(false),
                (Some(true), Some(true)) => Value::Bool(true),
                _ => Value::Null,
            })
        }
        "PG_IN_LIST" => {
            if args.len() < 2 {
                return Err(invalid("IN list requires at least 2 operands"));
            }
            let lhs = eval(&args[0])?;
            if lhs == Value::Null {
                return Ok(Value::Null);
            }
            let mut saw_null = false;
            for item in &args[1..] {
                let rv = eval(item)?;
                if rv == Value::Null {
                    saw_null = true;
                } else if safe_sql_cmp(&lhs, &rv)? == Some(Ordering::Equal) {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(if saw_null {
                Value::Null
            } else {
                Value::Bool(false)
            })
        }
        "PG_CMP_ANY_LIST" | "PG_CMP_ALL_LIST" => {
            if args.len() < 3 {
                return Err(invalid(format!("{name} requires op, lhs, and elements")));
            }
            let op_str = match eval(&args[0])? {
                Value::Text(s) => s,
                _ => return Err(invalid(format!("{name} requires operator tag"))),
            };
            let cmp_op = match op_str.as_ref() {
                "=" => CmpOp::Eq,
                "<>" => CmpOp::Ne,
                "<" => CmpOp::Lt,
                "<=" => CmpOp::Le,
                ">" => CmpOp::Gt,
                ">=" => CmpOp::Ge,
                other => return Err(invalid(format!("unknown comparison operator {other:?}"))),
            };
            let lhs = eval(&args[1])?;
            let is_all = name == "PG_CMP_ALL_LIST";
            let mut saw_null = false;
            for item in &args[2..] {
                let rv = eval(item)?;
                if lhs == Value::Null || rv == Value::Null {
                    saw_null = true;
                    continue;
                }
                let matched = match safe_sql_cmp(&lhs, &rv)? {
                    Some(ord) => matches!(
                        (cmp_op, ord),
                        (CmpOp::Eq, Ordering::Equal)
                            | (CmpOp::Ne, Ordering::Less | Ordering::Greater)
                            | (CmpOp::Lt, Ordering::Less)
                            | (CmpOp::Le, Ordering::Less | Ordering::Equal)
                            | (CmpOp::Gt, Ordering::Greater)
                            | (CmpOp::Ge, Ordering::Greater | Ordering::Equal)
                    ),
                    None => false,
                };
                if is_all && !matched {
                    return Ok(Value::Bool(false));
                }
                if !is_all && matched {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(if saw_null {
                Value::Null
            } else {
                Value::Bool(is_all)
            })
        }
        "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" => {
            if args.len() != 1 {
                return Err(invalid(format!("{name} requires exactly 1 argument")));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => Ok(Value::Int64(s.chars().count() as i64)),
                Value::Bytes(b) if name == "LENGTH" => Ok(Value::Int64(b.len() as i64)),
                other => Err(invalid(format!(
                    "{name} requires Text argument, found {:?}",
                    value_data_type(&other)
                ))),
            }
        }
        "OCTET_LENGTH" => {
            if args.len() != 1 {
                return Err(invalid("OCTET_LENGTH requires exactly 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => Ok(Value::Int64(s.len() as i64)),
                Value::Bytes(b) => Ok(Value::Int64(b.len() as i64)),
                other => Err(invalid(format!(
                    "OCTET_LENGTH requires Text or Bytes argument, found {:?}",
                    value_data_type(&other)
                ))),
            }
        }
        "STRPOS" => {
            if args.len() != 2 {
                return Err(invalid("STRPOS requires 2 arguments"));
            }
            let hay = eval(&args[0])?;
            let sub = eval(&args[1])?;
            if hay == Value::Null || sub == Value::Null {
                return Ok(Value::Null);
            }
            let (Value::Text(haystack), Value::Text(needle)) = (hay, sub) else {
                return Err(invalid("STRPOS requires Text arguments"));
            };
            let pos = if needle.is_empty() {
                1
            } else {
                match haystack.find(needle.as_ref()) {
                    Some(byte_idx) => haystack[..byte_idx].chars().count() as i64 + 1,
                    None => 0,
                }
            };
            Ok(Value::Int64(pos))
        }
        "REPEAT" => {
            if args.len() != 2 {
                return Err(invalid("REPEAT requires 2 arguments"));
            }
            let s = eval(&args[0])?;
            let n = eval(&args[1])?;
            if s == Value::Null || n == Value::Null {
                return Ok(Value::Null);
            }
            let (Value::Text(s), Value::Int64(n)) = (s, n) else {
                return Err(invalid("REPEAT requires (Text, Int) arguments"));
            };
            if n <= 0 || s.is_empty() {
                return Ok(Value::text(""));
            }
            let count = usize::try_from(n).unwrap_or(usize::MAX);
            const MAX_REPEAT_BYTES: usize = 1024 * 1024;
            let out_len = count.saturating_mul(s.len());
            if out_len > MAX_REPEAT_BYTES {
                return Err(invalid("REPEAT result exceeds maximum allowed length"));
            }
            let _guard = reserve_scalar_bytes(out_len)?;
            Ok(Value::text(&s.repeat(count)))
        }
        "LEFT" | "RIGHT" => {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires 2 arguments")));
            }
            let s = eval(&args[0])?;
            let n = eval(&args[1])?;
            if s == Value::Null || n == Value::Null {
                return Ok(Value::Null);
            }
            let (Value::Text(s), Value::Int64(n)) = (s, n) else {
                return Err(invalid(format!("{name} requires (Text, Int) arguments")));
            };
            let _guard = reserve_scalar_bytes(s.len())?;
            let chars: Vec<char> = s.chars().collect();
            let total = chars.len();
            let slice: &[char] = if name == "LEFT" {
                if n >= 0 {
                    let take = usize::try_from(n).unwrap_or(total).min(total);
                    &chars[..take]
                } else {
                    let drop = usize::try_from(n.unsigned_abs())
                        .unwrap_or(total)
                        .min(total);
                    &chars[..total - drop]
                }
            } else if n >= 0 {
                let take = usize::try_from(n).unwrap_or(total).min(total);
                &chars[total - take..]
            } else {
                let drop = usize::try_from(n.unsigned_abs())
                    .unwrap_or(total)
                    .min(total);
                &chars[drop..]
            };
            let out: String = slice.iter().collect();
            Ok(Value::text(&out))
        }
        "REVERSE" => {
            if args.len() != 1 {
                return Err(invalid("REVERSE requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => {
                    let _guard = reserve_scalar_bytes(s.len())?;
                    let rev: String = s.chars().rev().collect();
                    Ok(Value::text(&rev))
                }
                other => Err(invalid(format!(
                    "REVERSE requires Text argument, found {:?}",
                    value_data_type(&other)
                ))),
            }
        }
        "REPLACE" => {
            if args.len() != 3 {
                return Err(invalid("REPLACE requires 3 arguments"));
            }
            let s = eval(&args[0])?;
            let from = eval(&args[1])?;
            let to = eval(&args[2])?;
            if s == Value::Null || from == Value::Null || to == Value::Null {
                return Ok(Value::Null);
            }
            let (Value::Text(s), Value::Text(from), Value::Text(to)) = (s, from, to) else {
                return Err(invalid("REPLACE requires Text arguments"));
            };
            if from.is_empty() {
                return Ok(Value::Text(s));
            }
            let out = bounded_replace(s.as_ref(), from.as_ref(), to.as_ref())?;
            Ok(Value::text(&out))
        }
        "CONCAT_WS" => {
            if args.is_empty() {
                return Err(invalid("CONCAT_WS requires at least 1 argument"));
            }
            let sep = eval(&args[0])?;
            if sep == Value::Null {
                return Ok(Value::Null);
            }
            let sep_str = format_pg_concat_arg(&sep)?;
            let mut out = String::new();
            let mut guard = crate::budget::BudgetGuard::new();
            let mut has_any = false;
            for arg in &args[1..] {
                crate::budget::check_cancel()?;
                let v = eval(arg)?;
                if v != Value::Null {
                    let piece = format_pg_concat_arg(&v)?;
                    let added = if has_any {
                        sep_str.len().saturating_add(piece.len())
                    } else {
                        piece.len()
                    };
                    let new_len = out.len().saturating_add(added);
                    if new_len > MAX_SCALAR_STRING_BYTES {
                        return Err(invalid(format!(
                            "CONCAT_WS result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
                        )));
                    }
                    guard.reserve(added)?;
                    if has_any {
                        out.push_str(&sep_str);
                    }
                    out.push_str(&piece);
                    has_any = true;
                }
            }
            Ok(Value::text(&out))
        }
        "GREATEST" | "LEAST" => {
            if args.is_empty() {
                return Err(invalid(format!("{name} requires at least 1 argument")));
            }
            let want = if name == "GREATEST" {
                Ordering::Greater
            } else {
                Ordering::Less
            };
            let mut best: Option<Value> = None;
            for arg in args {
                let v = eval(arg)?;
                if v == Value::Null {
                    continue;
                }
                match &best {
                    None => best = Some(v),
                    Some(cur) => {
                        let ord = safe_sql_cmp(&v, cur)?.ok_or_else(|| {
                            invalid(format!("{name} arguments are not comparable"))
                        })?;
                        if ord == want {
                            best = Some(v);
                        }
                    }
                }
            }
            Ok(best.unwrap_or(Value::Null))
        }
        "SUBSTR" | "SUBSTRING" => {
            if args.len() != 2 && args.len() != 3 {
                return Err(invalid(format!("{name} requires 2 or 3 arguments")));
            }
            let s = eval(&args[0])?;
            let start = eval(&args[1])?;
            let len = if args.len() == 3 {
                Some(eval(&args[2])?)
            } else {
                None
            };
            if s == Value::Null || start == Value::Null || len == Some(Value::Null) {
                return Ok(Value::Null);
            }
            let Value::Text(text) = s else {
                return Err(invalid(format!("{name} first argument must be Text")));
            };
            let Value::Int64(start_i) = start else {
                return Err(invalid(format!("{name} start argument must be Int64")));
            };
            // 1-based SQL indexing (PostgreSQL/SQLite): start <= 0 begins before character 1, so
            // any explicit length consumes positions [start, start + len - 1] intersected with
            // [1, char_count]. Slice `&str` directly via `char_indices` with zero intermediate
            // `Vec<char>` allocation.
            let (begin_char, end_char_opt): (usize, Option<usize>) = if start_i <= 0 {
                match len {
                    None => (0, None),
                    Some(Value::Int64(n)) => {
                        let end_1based = i128::from(start_i) + i128::from(n) - 1;
                        if end_1based <= 0 {
                            return Ok(Value::text(""));
                        }
                        (0, usize::try_from(end_1based).ok())
                    }
                    Some(_) => {
                        return Err(invalid(format!("{name} length argument must be Int64")));
                    }
                }
            } else {
                let Some(begin) = usize::try_from(start_i - 1).ok() else {
                    return Ok(Value::text(""));
                };
                match len {
                    None => (begin, None),
                    Some(Value::Int64(n)) if n <= 0 => return Ok(Value::text("")),
                    Some(Value::Int64(n)) => {
                        let end = usize::try_from(n)
                            .ok()
                            .and_then(|take| begin.checked_add(take));
                        (begin, end)
                    }
                    Some(_) => {
                        return Err(invalid(format!("{name} length argument must be Int64")));
                    }
                }
            };
            let mut start_byte: Option<usize> = (begin_char == 0).then_some(0);
            let mut end_byte: usize = text.len();
            if begin_char > 0 || end_char_opt.is_some() {
                for (idx, (b_idx, _)) in text.char_indices().enumerate() {
                    if (idx & 0x3ff) == 0 {
                        crate::budget::check_cancel()?;
                    }
                    if idx == begin_char {
                        start_byte = Some(b_idx);
                        if end_char_opt.is_none() {
                            break;
                        }
                    }
                    if end_char_opt == Some(idx) {
                        end_byte = b_idx;
                        break;
                    }
                }
            }
            let Some(sb) = start_byte else {
                return Ok(Value::text(""));
            };
            let eb = end_byte.max(sb);
            Ok(Value::text(&text[sb..eb]))
        }
        "JSON_EXTRACT" | "JSON_TEXT" | "JSON_FIELD" | "JSON_FIELD_TEXT" | "JSON_INT"
        | "JSON_FLOAT" | "JSON_BOOL" => {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires exactly 2 arguments")));
            }
            let doc = eval(&args[0])?;
            let path = eval(&args[1])?;
            if doc == Value::Null || path == Value::Null {
                return Ok(Value::Null);
            }
            let Value::Json(j) = doc else {
                return Err(invalid(format!(
                    "{name} first argument must be Json, found {:?}",
                    value_data_type(&doc)
                )));
            };
            match path {
                Value::Text(p) => match name {
                    "JSON_EXTRACT" => json_extract_raw(&j, &p),
                    "JSON_TEXT" => json_extract_text(&j, &p),
                    "JSON_FIELD" => json_field_raw(&j, &p),
                    "JSON_FIELD_TEXT" => json_field_text(&j, &p),
                    "JSON_INT" => json_extract_i64(&j, &p),
                    "JSON_FLOAT" => json_extract_f64(&j, &p),
                    "JSON_BOOL" => json_extract_bool(&j, &p),
                    _ => unreachable!(),
                },
                Value::Int64(idx) => match name {
                    "JSON_EXTRACT" | "JSON_FIELD" => json_extract_index_raw(&j, idx),
                    "JSON_TEXT" | "JSON_FIELD_TEXT" => json_extract_index_text(&j, idx),
                    "JSON_INT" => json_extract_index_i64(&j, idx),
                    "JSON_FLOAT" => json_extract_index_f64(&j, idx),
                    "JSON_BOOL" => json_extract_index_bool(&j, idx),
                    _ => unreachable!(),
                },
                other => Err(invalid(format!(
                    "{name} path argument must be Text or Int64, found {:?}",
                    value_data_type(&other)
                ))),
            }
        }
        "CONCAT_OP" => {
            if args.len() != 2 {
                return Err(invalid("operator || requires exactly 2 operands"));
            }
            let a = eval(&args[0])?;
            let b = eval(&args[1])?;
            if a == Value::Null || b == Value::Null {
                return Ok(Value::Null);
            }
            if !matches!(a, Value::Text(_)) && !matches!(b, Value::Text(_)) {
                return Err(invalid(format!(
                    "operator || requires at least one Text operand, found {:?} and {:?}",
                    value_data_type(&a),
                    value_data_type(&b)
                )));
            }
            let sa = a.format_text().ok_or_else(|| {
                invalid(format!(
                    "operator || cannot convert {:?} to Text",
                    value_data_type(&a)
                ))
            })?;
            let sb = b.format_text().ok_or_else(|| {
                invalid(format!(
                    "operator || cannot convert {:?} to Text",
                    value_data_type(&b)
                ))
            })?;
            let out_len = sa.len().saturating_add(sb.len());
            let _guard = reserve_scalar_bytes(out_len)?;
            let mut out = String::with_capacity(out_len);
            out.push_str(&sa);
            out.push_str(&sb);
            Ok(Value::text(&out))
        }
        "CONCAT" => {
            if args.is_empty() {
                return Err(invalid("CONCAT requires at least 1 argument"));
            }
            let mut guard = crate::budget::BudgetGuard::new();
            let mut out = String::new();
            for a in args {
                let v = eval(a)?;
                if v == Value::Null {
                    continue;
                }
                let piece = format_pg_concat_arg(&v)?;
                let next_len = out.len().saturating_add(piece.len());
                guard.reserve(piece.len())?;
                if next_len > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: next_len,
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                out.push_str(&piece);
            }
            Ok(Value::text(&out))
        }
        "MOD" => {
            if args.len() != 2 {
                return Err(invalid("MOD requires exactly 2 arguments"));
            }
            let a = eval(&args[0])?;
            let b = eval(&args[1])?;
            eval_arith(SqlArithOp::Mod, a, b)
        }
        "ROUND" => {
            if args.len() != 1 && args.len() != 2 {
                return Err(invalid("ROUND requires 1 or 2 arguments"));
            }
            let v = eval(&args[0])?;
            let digits = if args.len() == 2 {
                match eval(&args[1])? {
                    Value::Null => return Ok(Value::Null),
                    Value::Int64(d) => d,
                    other => {
                        return Err(invalid(format!(
                            "ROUND second argument must be Int64, found {:?}",
                            value_data_type(&other)
                        )));
                    }
                }
            } else {
                0
            };
            v.eval_round(digits)
        }
        "FLOOR" => {
            if args.len() != 1 {
                return Err(invalid("FLOOR requires exactly 1 argument"));
            }
            eval(&args[0])?.eval_floor()
        }
        "CEIL" | "CEILING" => {
            if args.len() != 1 {
                return Err(invalid(format!("{name} requires exactly 1 argument")));
            }
            eval(&args[0])?.eval_ceil()
        }
        "SQRT" => {
            if args.len() != 1 {
                return Err(invalid("SQRT requires exactly 1 argument"));
            }
            let Some(x) = eval_math_f64(eval(&args[0])?)? else {
                return Ok(Value::Null);
            };
            if x < 0.0 {
                return Err(Error::InvalidArgumentForPower {
                    message: "cannot take square root of a negative number".to_owned(),
                });
            }
            Ok(Value::float(x.sqrt()))
        }
        "POWER" | "POW" => {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires exactly 2 arguments")));
            }
            let Some(base) = eval_math_f64(eval(&args[0])?)? else {
                return Ok(Value::Null);
            };
            let Some(exp) = eval_math_f64(eval(&args[1])?)? else {
                return Ok(Value::Null);
            };
            if base == 0.0 && exp < 0.0 {
                return Err(Error::InvalidArgumentForPower {
                    message: "zero raised to a negative power is undefined".to_owned(),
                });
            }
            if base < 0.0 && exp.is_finite() && exp.fract() != 0.0 {
                return Err(Error::InvalidArgumentForPower {
                    message:
                        "a negative number raised to a non-integer power yields a complex result"
                            .to_owned(),
                });
            }
            let out = base.powf(exp);
            if base.is_finite() && exp.is_finite() && !out.is_finite() {
                return Err(Error::NumericOverflow);
            }
            Ok(Value::float(out))
        }
        "EXP" => {
            if args.len() != 1 {
                return Err(invalid("EXP requires exactly 1 argument"));
            }
            let Some(x) = eval_math_f64(eval(&args[0])?)? else {
                return Ok(Value::Null);
            };
            let out = x.exp();
            if x.is_finite() && !out.is_finite() {
                return Err(Error::NumericOverflow);
            }
            Ok(Value::float(out))
        }
        "LN" => {
            if args.len() != 1 {
                return Err(invalid("LN requires exactly 1 argument"));
            }
            let Some(x) = eval_math_f64(eval(&args[0])?)? else {
                return Ok(Value::Null);
            };
            if x <= 0.0 {
                return Err(Error::InvalidArgumentForLogarithm {
                    message: "cannot take logarithm of zero or a negative number".to_owned(),
                });
            }
            Ok(Value::float(x.ln()))
        }
        "CURRENT_TIMESTAMP" => {
            if args.len() > 1 {
                return Err(invalid("CURRENT_TIMESTAMP accepts at most 1 argument"));
            }
            let mut micros = current_stmt_utc_micros();
            if let Some(arg) = args.first() {
                let prec = match eval(arg)? {
                    Value::Int64(p) if (0..=6).contains(&p) => p as u32,
                    other => {
                        return Err(invalid(format!(
                            "CURRENT_TIMESTAMP precision must be integer 0..=6, found {other:?}"
                        )));
                    }
                };
                if prec < 6 {
                    let step = 10_i64.pow(6 - prec);
                    micros = micros.div_euclid(step) * step;
                }
            }
            Value::from_utc_micros(micros)
        }
        "NOW" => {
            if !args.is_empty() {
                return Err(invalid("NOW takes no arguments"));
            }
            Value::from_utc_micros(current_stmt_utc_micros())
        }
        "CURRENT_DATE" => {
            if !args.is_empty() {
                return Err(invalid("CURRENT_DATE takes no arguments"));
            }
            Value::date_from_utc_micros(current_stmt_utc_micros())
        }
        "DATE_TRUNC" => {
            if args.len() != 2 {
                return Err(invalid("DATE_TRUNC requires exactly 2 arguments"));
            }
            let field = eval(&args[0])?;
            let source = eval(&args[1])?;
            if field == Value::Null || source == Value::Null {
                return Ok(Value::Null);
            }
            let Value::Text(field_str) = field else {
                return Err(invalid(format!(
                    "DATE_TRUNC field must be Text, found {:?}",
                    value_data_type(&field)
                )));
            };
            source.eval_date_trunc(&field_str)
        }
        "EXTRACT" | "DATE_PART" => {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires exactly 2 arguments")));
            }
            let field = eval(&args[0])?;
            let source = eval(&args[1])?;
            if field == Value::Null || source == Value::Null {
                return Ok(Value::Null);
            }
            let Value::Text(field_str) = field else {
                return Err(invalid(format!(
                    "{name} field must be Text, found {:?}",
                    value_data_type(&field)
                )));
            };
            source.eval_extract(&field_str)
        }
        "VERSION" => {
            if !args.is_empty() {
                return Err(invalid("VERSION takes no arguments"));
            }
            Ok(Value::text("PostgreSQL 19.0 (RizzDB)"))
        }
        "CURRENT_DATABASE" => {
            if !args.is_empty() {
                return Err(invalid("CURRENT_DATABASE takes no arguments"));
            }
            Ok(Value::text("rizzdb"))
        }
        "CURRENT_SCHEMA" => {
            if !args.is_empty() {
                return Err(invalid("CURRENT_SCHEMA takes no arguments"));
            }
            Ok(Value::text("public"))
        }
        "CURRENT_SCHEMAS" => {
            if args.len() != 1 {
                return Err(invalid("CURRENT_SCHEMAS requires 1 boolean argument"));
            }
            let include_implicit = match eval(&args[0])? {
                Value::Bool(b) => b,
                Value::Null => return Ok(Value::Null),
                other => {
                    return Err(invalid(format!(
                        "CURRENT_SCHEMAS expects Bool, found {:?}",
                        value_data_type(&other)
                    )));
                }
            };
            Ok(Value::text(if include_implicit {
                "{pg_catalog,public}"
            } else {
                "{public}"
            }))
        }
        "CURRENT_USER" | "SESSION_USER" => {
            if !args.is_empty() {
                return Err(invalid(format!("{name} takes no arguments")));
            }
            Ok(Value::text("rizzdb"))
        }
        "PG_BACKEND_PID" => {
            if !args.is_empty() {
                return Err(invalid("PG_BACKEND_PID takes no arguments"));
            }
            Ok(Value::Int64(i64::from(std::process::id())))
        }
        "PG_TABLE_IS_VISIBLE" | "PG_TYPE_IS_VISIBLE" => {
            if args.len() != 1 {
                return Err(invalid(format!("{name} requires 1 argument")));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                _ => Ok(Value::Bool(true)),
            }
        }
        "PG_GET_USERBYID" => {
            if args.len() != 1 {
                return Err(invalid("PG_GET_USERBYID requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                _ => Ok(Value::text("rizzdb")),
            }
        }
        "FORMAT_TYPE" => {
            if args.len() != 2 {
                return Err(invalid("FORMAT_TYPE requires 2 arguments"));
            }
            let oid = match eval(&args[0])? {
                Value::Null => return Ok(Value::Null),
                Value::Int64(n) => n,
                Value::Text(s) => s
                    .parse::<i64>()
                    .map_err(|_| invalid(format!("invalid type oid {s:?}")))?,
                other => {
                    return Err(invalid(format!(
                        "FORMAT_TYPE expects integer oid, found {:?}",
                        value_data_type(&other)
                    )));
                }
            };
            let typmod = match eval(&args[1])? {
                Value::Null => -1,
                Value::Int64(n) => n,
                Value::Text(s) => s.parse::<i64>().unwrap_or(-1),
                other => {
                    return Err(invalid(format!(
                        "FORMAT_TYPE expects integer typmod, found {:?}",
                        value_data_type(&other)
                    )));
                }
            };
            Ok(Value::text(&DataType::format_pg_type_oid(oid, typmod)))
        }
        "PG_GET_EXPR" => {
            if !(2..=3).contains(&args.len()) {
                return Err(invalid("PG_GET_EXPR requires 2 or 3 arguments"));
            }
            let expr_val = eval(&args[0])?;
            let _ = eval(&args[1])?;
            if let Some(a2) = args.get(2) {
                let _ = eval(a2)?;
            }
            match expr_val {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => Ok(Value::Text(s)),
                other => Ok(Value::text(&other.format_text().unwrap_or_default())),
            }
        }
        "PG_GET_CONSTRAINTDEF" => {
            if !(1..=2).contains(&args.len()) {
                return Err(invalid("PG_GET_CONSTRAINTDEF requires 1 or 2 arguments"));
            }
            let oid = match eval(&args[0])? {
                Value::Null => return Ok(Value::Null),
                Value::Int64(n) => n,
                Value::Text(s) => s.parse::<i64>().unwrap_or(0),
                _ => return Ok(Value::Null),
            };
            if let Some(a1) = args.get(1) {
                let _ = eval(a1)?;
            }
            Ok(super::pg_catalog::lookup_constraintdef(oid)
                .map_or(Value::Null, |s| Value::text(&s)))
        }
        "PG_GET_INDEXDEF" => {
            if !(1..=3).contains(&args.len()) {
                return Err(invalid("PG_GET_INDEXDEF requires 1 to 3 arguments"));
            }
            let oid = match eval(&args[0])? {
                Value::Null => return Ok(Value::Null),
                Value::Int64(n) => n,
                Value::Text(s) => s.parse::<i64>().unwrap_or(0),
                _ => return Ok(Value::Null),
            };
            for a in &args[1..] {
                let _ = eval(a)?;
            }
            Ok(super::pg_catalog::lookup_indexdef(oid).map_or(Value::Null, |s| Value::text(&s)))
        }
        "OBJ_DESCRIPTION" | "COL_DESCRIPTION" | "PG_GET_SERIAL_SEQUENCE" => {
            for a in args {
                let _ = eval(a)?;
            }
            Ok(Value::Null)
        }
        "PG_ENCODING_TO_CHAR" => {
            if args.len() != 1 {
                return Err(invalid("PG_ENCODING_TO_CHAR requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                _ => Ok(Value::text("UTF8")),
            }
        }
        "QUOTE_IDENT" => {
            if args.len() != 1 {
                return Err(invalid("QUOTE_IDENT requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                Value::Text(s) => {
                    let simple = !s.is_empty()
                        && s.bytes().enumerate().all(|(i, b)| {
                            b.is_ascii_lowercase() || b == b'_' || (i > 0 && b.is_ascii_digit())
                        });
                    if simple {
                        Ok(Value::Text(s))
                    } else {
                        let quotes = s.bytes().filter(|&b| b == b'"').count();
                        let out_len = s.len().saturating_add(quotes).saturating_add(2);
                        let _guard = reserve_scalar_bytes(out_len)?;
                        let mut out = String::with_capacity(out_len);
                        out.push('"');
                        for ch in s.chars() {
                            if ch == '"' {
                                out.push_str("\"\"");
                            } else {
                                out.push(ch);
                            }
                        }
                        out.push('"');
                        Ok(Value::text(&out))
                    }
                }
                other => Ok(Value::text(&other.format_text().unwrap_or_default())),
            }
        }
        "CURRENT_SETTING" => {
            if !(1..=2).contains(&args.len()) {
                return Err(invalid("CURRENT_SETTING requires 1 or 2 arguments"));
            }
            let key = match eval(&args[0])? {
                Value::Null => return Ok(Value::Null),
                Value::Text(s) => s.to_ascii_lowercase(),
                other => {
                    return Err(invalid(format!(
                        "CURRENT_SETTING expects Text, found {:?}",
                        value_data_type(&other)
                    )));
                }
            };
            let missing_ok = match args.get(1) {
                Some(a) => matches!(eval(a)?, Value::Bool(true)),
                None => false,
            };
            let val = match key.as_str() {
                "server_version" => Some("19.0 (RizzDB)"),
                "server_version_num" => Some("190000"),
                "server_encoding" | "client_encoding" => Some("UTF8"),
                "standard_conforming_strings" => Some("on"),
                "timezone" => Some("UTC"),
                "datestyle" => Some("ISO, MDY"),
                "intervalstyle" => Some("postgres"),
                "search_path" => Some("\"$user\", public"),
                "transaction_isolation" | "default_transaction_isolation" => {
                    Some("repeatable read")
                }
                "transaction_read_only" | "default_transaction_read_only" => Some("off"),
                _ => None,
            };
            match val {
                Some(v) => Ok(Value::text(v)),
                None if missing_ok => Ok(Value::Null),
                None => Err(invalid(format!(
                    "unrecognized configuration parameter {key:?}"
                ))),
            }
        }
        "PG_ARRAY" => {
            let mut out = String::from("{");
            let mut guard = crate::budget::BudgetGuard::new();
            let mut first = true;
            for a in args {
                crate::budget::check_cancel()?;
                let piece = match eval(a)? {
                    Value::Null => "NULL".to_owned(),
                    Value::Text(s) => format_pg_array_element(Some(&s)),
                    other => {
                        format_pg_array_element(Some(&other.format_text().unwrap_or_default()))
                    }
                };
                let added = piece.len().saturating_add(usize::from(!first));
                let projected = out.len().saturating_add(added).saturating_add(1);
                if projected > MAX_SCALAR_STRING_BYTES {
                    return Err(invalid(format!(
                        "ARRAY result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
                    )));
                }
                guard.reserve(added)?;
                if !first {
                    out.push(',');
                }
                out.push_str(&piece);
                first = false;
            }
            out.push('}');
            Ok(Value::text(&out))
        }
        "PG_ARRAY_SUBQUERY" => {
            if args.len() != 1 {
                return Err(invalid("ARRAY(subquery) requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::text("{}")),
                Value::Text(s) => {
                    let elem = format_pg_array_element(Some(&s));
                    let _guard = reserve_scalar_bytes(elem.len().saturating_add(2))?;
                    Ok(Value::text(&format!("{{{elem}}}")))
                }
                other => {
                    let elem =
                        format_pg_array_element(Some(&other.format_text().unwrap_or_default()));
                    let _guard = reserve_scalar_bytes(elem.len().saturating_add(2))?;
                    Ok(Value::text(&format!("{{{elem}}}")))
                }
            }
        }
        "ARRAY_TO_STRING" => {
            if !(2..=3).contains(&args.len()) {
                return Err(invalid("ARRAY_TO_STRING requires 2 or 3 arguments"));
            }
            let arr = eval(&args[0])?;
            let delim = eval(&args[1])?;
            let null_str_val = match args.get(2) {
                Some(a2) => eval(a2)?,
                None => Value::Null,
            };
            if arr == Value::Null || delim == Value::Null {
                return Ok(Value::Null);
            }
            let delim_str = match &delim {
                Value::Text(s) => s.as_ref(),
                other => {
                    return Err(invalid(format!(
                        "ARRAY_TO_STRING delimiter must be Text, found {:?}",
                        value_data_type(other)
                    )));
                }
            };
            let null_replacement: Option<&str> = match &null_str_val {
                Value::Null => None,
                Value::Text(s) => Some(s.as_ref()),
                other => {
                    return Err(invalid(format!(
                        "ARRAY_TO_STRING null_string must be Text, found {:?}",
                        value_data_type(other)
                    )));
                }
            };
            let raw = match &arr {
                Value::Text(s) => s.as_ref(),
                other => {
                    return Ok(Value::text(&other.format_text().unwrap_or_default()));
                }
            };
            let (parsed, _parse_guard) = parse_pg_array(raw)?;
            let mut out_elems: Vec<&str> = Vec::with_capacity(parsed.len());
            for (idx, elem) in parsed.iter().enumerate() {
                if (idx & 0x3ff) == 0 {
                    crate::budget::check_cancel()?;
                }
                match elem {
                    Some(s) => out_elems.push(s.as_str()),
                    None => {
                        if let Some(repl) = null_replacement {
                            out_elems.push(repl);
                        }
                    }
                }
            }
            let total_bytes = out_elems
                .iter()
                .map(|e| e.len())
                .fold(0usize, usize::saturating_add)
                .saturating_add(
                    out_elems
                        .len()
                        .saturating_sub(1)
                        .saturating_mul(delim_str.len()),
                );
            let _guard = reserve_scalar_bytes(total_bytes)?;
            Ok(Value::text(&out_elems.join(delim_str)))
        }
        "PG_ANY_EQ" => {
            if args.len() != 2 {
                return Err(invalid("ANY() requires 2 operands"));
            }
            let lhs = eval(&args[0])?;
            let rhs = eval(&args[1])?;
            eval_pg_array_cmp(CmpOp::Eq, false, lhs, rhs)
        }
        "PG_CMP_ANY_ARRAY" | "PG_CMP_ALL_ARRAY" => {
            if args.len() != 3 {
                return Err(invalid(format!("{name} requires 3 operands")));
            }
            let op_val = eval(&args[0])?;
            let Value::Text(tag) = op_val else {
                return Err(invalid(format!("{name} expects operator tag")));
            };
            let op = match tag.as_ref() {
                "=" => CmpOp::Eq,
                "<>" => CmpOp::Ne,
                "<" => CmpOp::Lt,
                "<=" => CmpOp::Le,
                ">" => CmpOp::Gt,
                ">=" => CmpOp::Ge,
                other => return Err(invalid(format!("unknown comparison operator {other:?}"))),
            };
            let lhs = eval(&args[1])?;
            let rhs = eval(&args[2])?;
            eval_pg_array_cmp(op, name == "PG_CMP_ALL_ARRAY", lhs, rhs)
        }
        "PG_CAST_NUMERIC" => {
            if args.len() != 1 {
                return Err(invalid("CAST to NUMERIC requires 1 argument"));
            }
            eval(&args[0])?.cast_unbounded_numeric()
        }
        "PG_REGEX_MATCH" | "PG_REGEX_IMATCH" => {
            if args.len() != 2 {
                return Err(invalid(format!("{name} requires 2 arguments")));
            }
            let lhs = eval(&args[0])?;
            let rhs = eval(&args[1])?;
            if lhs == Value::Null || rhs == Value::Null {
                return Ok(Value::Null);
            }
            let (Value::Text(text), Value::Text(pat)) = (lhs, rhs) else {
                return Err(invalid("regex match requires Text operands"));
            };
            let case_insensitive = name == "PG_REGEX_IMATCH";
            Ok(Value::Bool(super::regex::pg_regex_match(
                &text,
                &pat,
                case_insensitive,
            )?))
        }
        "PG_LIKE_ESCAPE" | "PG_ILIKE_ESCAPE" => {
            if args.len() != 3 {
                return Err(invalid(format!("{name} requires 3 arguments")));
            }
            let lhs = eval(&args[0])?;
            let rhs = eval(&args[1])?;
            let esc = eval(&args[2])?;
            if lhs == Value::Null || rhs == Value::Null || esc == Value::Null {
                return Ok(Value::Null);
            }
            let (Value::Text(text), Value::Text(pat), Value::Text(esc_s)) = (lhs, rhs, esc) else {
                return Err(invalid("LIKE ESCAPE requires Text operands"));
            };
            let mut esc_chars = esc_s.chars();
            let raw_esc = esc_chars.next();
            if esc_chars.next().is_some() {
                return Err(invalid(
                    "invalid escape string: Escape string must be empty or one character",
                ));
            }
            let ci = name == "PG_ILIKE_ESCAPE";
            let mut work_guard = crate::budget::BudgetGuard::new();
            let est_bytes = text
                .len()
                .saturating_add(pat.len())
                .saturating_mul(std::mem::size_of::<char>() + usize::from(ci) * 2)
                .saturating_add(pat.len().saturating_mul(std::mem::size_of::<LikeToken>()));
            work_guard.reserve(est_bytes)?;
            let (t, p, esc_ch): (Vec<char>, Vec<char>, Option<char>) = if ci {
                let folded_esc = raw_esc.and_then(|c| c.to_lowercase().next());
                (
                    text.to_lowercase().chars().collect(),
                    pat.to_lowercase().chars().collect(),
                    folded_esc,
                )
            } else {
                (text.chars().collect(), pat.chars().collect(), raw_esc)
            };
            let matched = like_match_escape(&t, &p, esc_ch)?;
            drop(work_guard);
            Ok(Value::Bool(matched))
        }
        "PG_REGCLASS" => {
            if args.len() != 1 {
                return Err(invalid("PG_REGCLASS requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                // `oid::regclass` formats as relation name (regclassout).
                Value::Int64(oid) => Ok(Value::text(
                    &super::pg_catalog::lookup_regclass(oid).unwrap_or_else(|| oid.to_string()),
                )),
                // `'100001'::regclass` or `'users'::regclass` resolves to OID (regclassin).
                Value::Text(s) => {
                    let trimmed = s.trim();
                    if let Ok(oid) = trimmed.parse::<i64>() {
                        return Ok(Value::Int64(oid));
                    }
                    if let Some(oid) = super::pg_catalog::lookup_regclass_oid(trimmed) {
                        return Ok(Value::Int64(oid));
                    }
                    Ok(Value::Text(s))
                }
                other => Ok(Value::text(&other.format_text().unwrap_or_default())),
            }
        }
        "TO_REGTYPE" => {
            if args.len() != 1 {
                return Err(invalid("TO_REGTYPE requires 1 argument"));
            }
            let Value::Text(s) = eval(&args[0])? else {
                return Ok(Value::Null);
            };
            let bare = s
                .trim()
                .trim_matches('"')
                .strip_prefix("pg_catalog.")
                .unwrap_or(s.trim().trim_matches('"'));
            let oid = match bare.to_ascii_lowercase().as_str() {
                "bool" | "boolean" => Some(16),
                "bytea" => Some(17),
                "name" => Some(19),
                "int8" | "bigint" => Some(20),
                "int2" | "smallint" => Some(21),
                "int4" | "int" | "integer" => Some(23),
                "text" => Some(25),
                "oid" => Some(26),
                "json" => Some(114),
                "float4" | "real" => Some(700),
                "float8" | "double precision" => Some(701),
                "bpchar" | "char" | "character" => Some(1042),
                "varchar" | "character varying" => Some(1043),
                "date" => Some(1082),
                "timestamp" | "timestamp without time zone" => Some(1114),
                "timestamptz" | "timestamp with time zone" => Some(1184),
                "numeric" | "decimal" => Some(1700),
                "regclass" => Some(2205),
                "regtype" => Some(2206),
                "uuid" => Some(2950),
                "jsonb" => Some(3802),
                _ => None,
            };
            Ok(oid.map(Value::Int64).unwrap_or(Value::Null))
        }
        "TO_REGCLASS" => {
            if args.len() != 1 {
                return Err(invalid("TO_REGCLASS requires 1 argument"));
            }
            let Value::Text(s) = eval(&args[0])? else {
                return Ok(Value::Null);
            };
            Ok(
                super::pg_catalog::lookup_regclass_oid(s.trim().trim_matches('"'))
                    .map(Value::Int64)
                    .unwrap_or(Value::Null),
            )
        }
        "TO_REGNAMESPACE" => {
            if args.len() != 1 {
                return Err(invalid("TO_REGNAMESPACE requires 1 argument"));
            }
            let Value::Text(s) = eval(&args[0])? else {
                return Ok(Value::Null);
            };
            let oid = match s.trim().trim_matches('"').to_ascii_lowercase().as_str() {
                "pg_catalog" => Some(super::pg_catalog::OID_NS_PG_CATALOG),
                "public" => Some(super::pg_catalog::OID_NS_PUBLIC),
                "information_schema" => Some(super::pg_catalog::OID_NS_INFO_SCHEMA),
                _ => None,
            };
            Ok(oid.map(Value::Int64).unwrap_or(Value::Null))
        }
        "PG_PARTITION_ANCESTORS" => {
            if args.len() != 1 {
                return Err(invalid("PG_PARTITION_ANCESTORS requires 1 argument"));
            }
            match eval(&args[0])? {
                Value::Null => Ok(Value::Null),
                Value::Int64(oid) => Ok(Value::Int64(oid)),
                Value::Text(s) => {
                    let trimmed = s.trim();
                    if let Ok(oid) = trimmed.parse::<i64>() {
                        Ok(Value::Int64(oid))
                    } else {
                        Ok(super::pg_catalog::lookup_regclass_oid(trimmed)
                            .map(Value::Int64)
                            .unwrap_or(Value::Null))
                    }
                }
                _ => Ok(Value::Null),
            }
        }
        "PG_GET_TRIGGERDEF" => {
            if !(1..=2).contains(&args.len()) {
                return Err(invalid("PG_GET_TRIGGERDEF requires 1 or 2 arguments"));
            }
            for a in args {
                let _ = eval(a)?;
            }
            Ok(Value::Null)
        }
        "PG_COLLATION_IS_VISIBLE" => {
            if args.len() != 1 {
                return Err(invalid("PG_COLLATION_IS_VISIBLE requires 1 argument"));
            }
            let _ = eval(&args[0])?;
            Ok(Value::Bool(true))
        }
        "JSON_BUILD_OBJECT" | "JSONB_BUILD_OBJECT" => {
            let (pairs, rem) = args.as_chunks::<2>();
            if !rem.is_empty() {
                return Err(invalid(
                    "JSON_BUILD_OBJECT requires an even number of arguments",
                ));
            }
            let mut guard = crate::budget::BudgetGuard::new();
            let mut out = String::from("{");
            for pair in pairs {
                if out.len() > 1 {
                    out.push(',');
                }
                let k = eval(&pair[0])?;
                let v = eval(&pair[1])?;
                let k_owned;
                let k_str: &str = match &k {
                    Value::Text(s) => s.as_ref(),
                    Value::Null => return Err(invalid("JSON_BUILD_OBJECT key must not be NULL")),
                    other => {
                        k_owned = other.format_text().unwrap_or_default();
                        &k_owned
                    }
                };
                push_json_quoted_checked(&mut out, k_str, &mut guard)?;
                out.push(':');
                match v {
                    Value::Null => push_scalar_str_checked(&mut out, "null", &mut guard)?,
                    Value::Bool(b) => push_scalar_str_checked(
                        &mut out,
                        if b { "true" } else { "false" },
                        &mut guard,
                    )?,
                    Value::Json(j) => push_scalar_str_checked(&mut out, j.as_str(), &mut guard)?,
                    Value::Text(s) => push_json_quoted_checked(&mut out, &s, &mut guard)?,
                    other => {
                        if let Some(num) = other.format_json_number() {
                            push_scalar_str_checked(&mut out, &num, &mut guard)?;
                        } else {
                            let s = other.format_text().unwrap_or_default();
                            push_json_quoted_checked(&mut out, &s, &mut guard)?;
                        }
                    }
                }
            }
            out.push('}');
            let parsed = rizzdb_core::Json::parse(&out).map(Value::Json);
            drop(guard);
            parsed
        }
        "PG_RELATION_IS_PUBLISHABLE" => {
            if args.len() != 1 {
                return Err(invalid("PG_RELATION_IS_PUBLISHABLE requires 1 argument"));
            }
            let _ = eval(&args[0])?;
            Ok(Value::Bool(false))
        }
        "PG_GET_STATISTICSOBJDEF_COLUMNS" => {
            if args.len() != 1 {
                return Err(invalid(
                    "PG_GET_STATISTICSOBJDEF_COLUMNS requires 1 argument",
                ));
            }
            let _ = eval(&args[0])?;
            Ok(Value::Null)
        }
        "ARRAY_UPPER" => {
            if args.len() != 2 {
                return Err(invalid("ARRAY_UPPER requires 2 arguments"));
            }
            let arr = eval(&args[0])?;
            let dim = eval(&args[1])?;
            let (Value::Text(raw), Value::Int64(d)) = (arr, dim) else {
                return Ok(Value::Null);
            };
            if d != 1 {
                return Ok(Value::Null);
            }
            let (elems, _parse_guard) = parse_pg_array(&raw)?;
            if elems.is_empty() {
                Ok(Value::Null)
            } else {
                Ok(Value::Int64(elems.len() as i64))
            }
        }
        "PG_ARRAY_INDEX" => {
            if args.len() != 2 {
                return Err(invalid("array subscript requires 2 operands"));
            }
            let arr = eval(&args[0])?;
            let idx = eval(&args[1])?;
            let (Value::Text(raw), Value::Int64(i)) = (arr, idx) else {
                return Ok(Value::Null);
            };
            if i < 1 {
                return Ok(Value::Null);
            }
            let (elems, _parse_guard) = parse_pg_array(&raw)?;
            Ok(match elems.get((i - 1) as usize) {
                Some(Some(s)) => Value::text(s),
                _ => Value::Null,
            })
        }
        "STRING_AGG" | "STRING_AGG_DISTINCT" => Err(invalid(
            "aggregate function STRING_AGG is not allowed in this clause",
        )),
        _ => Err(invalid(format!("unknown scalar function {name:?}"))),
    }
}

/// Hard ceiling on a single dynamically constructed scalar string/array/JSON result.
const MAX_SCALAR_STRING_BYTES: usize = 16 * 1024 * 1024;

/// Checks cancellation, enforces both the active [`QueryMemoryPool`] and the per-value
/// hard ceiling before allocating a dynamically constructed scalar string/buffer, and returns
/// a guard that refunds transient bytes once the intermediate buffer is dropped.
fn reserve_scalar_bytes(bytes: usize) -> Result<crate::budget::BudgetGuard> {
    crate::budget::check_cancel()?;
    let mut guard = crate::budget::BudgetGuard::new();
    guard.reserve(bytes)?;
    if bytes > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: bytes,
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    Ok(guard)
}

/// Formats a sequence of SQL values into PostgreSQL text-array literal syntax (`{1,2,NULL}`)
/// with cooperative cancellation and `QueryMemoryPool` + `MAX_SCALAR_STRING_BYTES` enforcement.
pub(super) fn format_pg_array_values(values: &[Value]) -> Result<Value> {
    let mut out = String::from("{");
    let mut guard = crate::budget::BudgetGuard::new();
    for (idx, val) in values.iter().enumerate() {
        if (idx & 255) == 0 {
            crate::budget::check_cancel()?;
        }
        let piece = match val {
            Value::Null => "NULL".to_owned(),
            Value::Text(s) => format_pg_array_element(Some(s)),
            other => format_pg_array_element(Some(&other.format_text().unwrap_or_default())),
        };
        let added = piece.len().saturating_add(usize::from(idx > 0));
        let projected = out.len().saturating_add(added).saturating_add(1);
        if projected > MAX_SCALAR_STRING_BYTES {
            return Err(invalid(format!(
                "ARRAY result exceeds maximum allowed string size ({MAX_SCALAR_STRING_BYTES} bytes)"
            )));
        }
        guard.reserve(added)?;
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&piece);
    }
    out.push('}');
    Ok(Value::text(&out))
}

/// Performs `REPLACE(s, from, to)` while computing and charging the exact output size before
/// allocating the result buffer, with cooperative cancellation across long inputs.
fn bounded_replace(s: &str, from: &str, to: &str) -> Result<String> {
    if from.is_empty() {
        return Ok(s.to_owned());
    }
    let growth_per_match = to.len().saturating_sub(from.len());
    let mut matches = 0usize;
    for (i, _) in s.match_indices(from).enumerate() {
        matches += 1;
        if i & 0x3ff == 0 {
            crate::budget::check_cancel()?;
            if growth_per_match > 0 {
                let est = s
                    .len()
                    .saturating_add(matches.saturating_mul(growth_per_match));
                if est > MAX_SCALAR_STRING_BYTES {
                    let _ = reserve_scalar_bytes(est)?;
                }
            }
        }
    }
    if matches == 0 {
        return Ok(s.to_owned());
    }
    let removed = matches.saturating_mul(from.len());
    let added = matches.saturating_mul(to.len());
    let out_len = s.len().saturating_sub(removed).saturating_add(added);
    let _guard = reserve_scalar_bytes(out_len)?;
    let mut out = String::with_capacity(out_len);
    let mut last = 0usize;
    for (i, (pos, _)) in s.match_indices(from).enumerate() {
        if i & 0x3ff == 0 {
            crate::budget::check_cancel()?;
        }
        out.push_str(&s[last..pos]);
        out.push_str(to);
        last = pos + from.len();
    }
    out.push_str(&s[last..]);
    Ok(out)
}

fn push_scalar_str_checked(
    out: &mut String,
    s: &str,
    guard: &mut crate::budget::BudgetGuard,
) -> Result<()> {
    let next_len = out.len().saturating_add(s.len());
    if next_len > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: next_len,
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    guard.reserve(s.len())?;
    out.push_str(s);
    Ok(())
}

fn push_json_quoted_checked(
    out: &mut String,
    s: &str,
    guard: &mut crate::budget::BudgetGuard,
) -> Result<()> {
    push_scalar_str_checked(out, "\"", guard)?;
    let mut pending = 0usize;
    let mut chunk_start = out.len();
    for (idx, ch) in s.chars().enumerate() {
        if (idx & 0x3ff) == 0 {
            crate::budget::check_cancel()?;
        }
        let added = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' => 2,
            c if (c as u32) < 0x20 => 6,
            c => c.len_utf8(),
        };
        let next_len = out.len().saturating_add(added).saturating_add(1);
        if next_len > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: next_len,
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        pending = pending.saturating_add(added);
        if pending >= 4096 {
            guard.reserve(pending)?;
            pending = 0;
            chunk_start = out.len();
        }
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    let _ = chunk_start;
    if pending > 0 {
        guard.reserve(pending)?;
    }
    push_scalar_str_checked(out, "\"", guard)?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum LikeToken {
    AnySeq,
    AnyChar,
    Literal(char),
}

fn like_match_escape(text: &[char], pat: &[char], esc: Option<char>) -> Result<bool> {
    let mut tokens = Vec::with_capacity(pat.len());
    let mut i = 0usize;
    while i < pat.len() {
        if (i & 0x3ff) == 0 {
            crate::budget::check_cancel()?;
        }
        if esc == Some(pat[i]) {
            if i + 1 >= pat.len() {
                return Err(invalid("LIKE pattern must not end with escape character"));
            }
            tokens.push(LikeToken::Literal(pat[i + 1]));
            i += 2;
        } else if pat[i] == '%' {
            if !matches!(tokens.last(), Some(LikeToken::AnySeq)) {
                tokens.push(LikeToken::AnySeq);
            }
            i += 1;
        } else if pat[i] == '_' {
            tokens.push(LikeToken::AnyChar);
            i += 1;
        } else {
            tokens.push(LikeToken::Literal(pat[i]));
            i += 1;
        }
    }
    let mut ti = 0usize;
    let mut pi = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    let mut steps = 0usize;
    while ti < text.len() {
        steps = steps.wrapping_add(1);
        if steps & 0x3ff == 0 {
            crate::budget::check_cancel()?;
        }
        if pi < tokens.len() {
            match tokens[pi] {
                LikeToken::AnySeq => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                LikeToken::AnyChar => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                LikeToken::Literal(ch) if text[ti] == ch => {
                    ti += 1;
                    pi += 1;
                    continue;
                }
                LikeToken::Literal(_) => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return Ok(false);
        }
    }
    while pi < tokens.len() && matches!(tokens[pi], LikeToken::AnySeq) {
        pi += 1;
    }
    Ok(pi == tokens.len())
}

fn format_pg_array_element(val: Option<&str>) -> String {
    let Some(s) = val else {
        return "NULL".to_owned();
    };
    let needs_quote = s.is_empty()
        || s.eq_ignore_ascii_case("null")
        || s.chars()
            .any(|c| matches!(c, ',' | '{' | '}' | '"' | '\\') || c.is_whitespace());
    if !needs_quote {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        if ch == '"' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Parses a PostgreSQL array literal (`{...}`) preserving commas, escaped quotes/backslashes,
/// and distinguishing unquoted `NULL` (`None`) from quoted `"NULL"` (`Some("NULL")`).
/// Non-brace strings fall back to whitespace splitting for `int2vector` (`pg_index.indkey`).
/// Returns the elements together with a [`crate::budget::BudgetGuard`] metering their footprint.
fn parse_pg_array(raw: &str) -> Result<(Vec<Option<String>>, crate::budget::BudgetGuard)> {
    const ELEM_BASE_BYTES: usize = std::mem::size_of::<Option<String>>() + 32;
    let malformed = || {
        let preview: String = raw.chars().take(64).collect();
        Error::InvalidValue {
            message: format!("malformed array literal: {preview:?}"),
        }
    };
    crate::budget::check_cancel()?;
    let mut guard = crate::budget::BudgetGuard::new();
    let metered = crate::budget::metered();
    let mut pending_bytes = 0usize;
    let mut charge_elem = |extra: usize, guard: &mut crate::budget::BudgetGuard| -> Result<()> {
        if !metered {
            return Ok(());
        }
        pending_bytes = pending_bytes.saturating_add(ELEM_BASE_BYTES.saturating_add(extra));
        if pending_bytes >= 4096 {
            guard.reserve(pending_bytes)?;
            pending_bytes = 0;
        }
        Ok(())
    };
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        let mut elems = Vec::new();
        for (idx, s) in trimmed.split_whitespace().enumerate() {
            if (idx & 0xff) == 0 {
                crate::budget::check_cancel()?;
            }
            charge_elem(s.len(), &mut guard)?;
            elems.push(Some(s.to_owned()));
        }
        if pending_bytes > 0 {
            guard.reserve(pending_bytes)?;
        }
        return Ok((elems, guard));
    }
    if !trimmed.ends_with('}') {
        return Err(malformed());
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    if inner.trim().is_empty() {
        return Ok((Vec::new(), guard));
    }
    let mut elems = Vec::new();
    let mut chars = inner.chars().peekable();
    let mut elem_idx = 0usize;
    loop {
        if (elem_idx & 0xff) == 0 {
            crate::budget::check_cancel()?;
        }
        elem_idx = elem_idx.wrapping_add(1);
        while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
            chars.next();
        }
        match chars.peek() {
            Some('"') => {
                chars.next();
                let mut buf = String::new();
                let mut closed = false;
                let mut steps = 0usize;
                while let Some(c) = chars.next() {
                    steps = steps.wrapping_add(1);
                    if (steps & 0x3ff) == 0 {
                        crate::budget::check_cancel()?;
                    }
                    if c == '\\' {
                        let Some(esc) = chars.next() else {
                            return Err(malformed());
                        };
                        buf.push(esc);
                    } else if c == '"' {
                        closed = true;
                        break;
                    } else {
                        buf.push(c);
                    }
                }
                if !closed {
                    return Err(malformed());
                }
                charge_elem(buf.len(), &mut guard)?;
                elems.push(Some(buf));
                while matches!(chars.peek(), Some(c) if c.is_whitespace()) {
                    chars.next();
                }
                match chars.next() {
                    Some(',') => continue,
                    None => break,
                    Some(_) => return Err(malformed()),
                }
            }
            Some(',') | None => return Err(malformed()),
            Some(_) => {
                let mut buf = String::new();
                let mut saw_comma = false;
                let mut steps = 0usize;
                while let Some(c) = chars.next() {
                    steps = steps.wrapping_add(1);
                    if (steps & 0x3ff) == 0 {
                        crate::budget::check_cancel()?;
                    }
                    if c == ',' {
                        saw_comma = true;
                        break;
                    }
                    if c == '\\' {
                        let Some(esc) = chars.next() else {
                            return Err(malformed());
                        };
                        buf.push(esc);
                    } else if c == '{' || c == '}' || c == '"' {
                        return Err(malformed());
                    } else {
                        buf.push(c);
                    }
                }
                let tok = buf.trim();
                if tok.is_empty() {
                    return Err(malformed());
                }
                if tok.eq_ignore_ascii_case("null") {
                    charge_elem(0, &mut guard)?;
                    elems.push(None);
                } else {
                    charge_elem(tok.len(), &mut guard)?;
                    elems.push(Some(tok.to_owned()));
                }
                if saw_comma {
                    continue;
                }
                break;
            }
        }
    }
    if pending_bytes > 0 {
        guard.reserve(pending_bytes)?;
    }
    Ok((elems, guard))
}

fn eval_pg_array_cmp(op: CmpOp, is_all: bool, lhs: Value, rhs: Value) -> Result<Value> {
    if rhs == Value::Null {
        return Ok(Value::Null);
    }
    let rhs_str = match &rhs {
        Value::Text(s) => s.as_ref(),
        other => {
            if lhs == Value::Null {
                return Ok(Value::Null);
            }
            return Ok(match safe_sql_cmp(&lhs, other)? {
                None => Value::Null,
                Some(ord) => Value::Bool(op.holds(ord)),
            });
        }
    };
    let (elems, _parse_guard) = parse_pg_array(rhs_str)?;
    if elems.is_empty() {
        return Ok(Value::Bool(is_all));
    }
    if lhs == Value::Null {
        return Ok(Value::Null);
    }
    let lhs_dt = value_data_type(&lhs);
    let mut saw_null = false;
    for (idx, elem) in elems.into_iter().enumerate() {
        if (idx & 0xff) == 0 {
            crate::budget::check_cancel()?;
        }
        let Some(elem_str) = elem else {
            saw_null = true;
            continue;
        };
        let elem_val = match lhs_dt {
            Some(DataType::Text) | None => Value::text(&elem_str),
            Some(dt) => dt.parse_comparison_value(&elem_str)?,
        };
        match safe_sql_cmp(&lhs, &elem_val)? {
            None => saw_null = true,
            Some(ord) => {
                let holds = op.holds(ord);
                if !is_all && holds {
                    return Ok(Value::Bool(true));
                }
                if is_all && !holds {
                    return Ok(Value::Bool(false));
                }
            }
        }
    }
    if saw_null {
        Ok(Value::Null)
    } else {
        Ok(Value::Bool(is_all))
    }
}

fn format_pg_concat_arg(v: &Value) -> Result<String> {
    match v {
        Value::Bool(b) => Ok(if *b { "t" } else { "f" }.to_owned()),
        other => other.format_text().ok_or_else(|| {
            invalid(format!(
                "CONCAT cannot convert {:?} to Text",
                value_data_type(other)
            ))
        }),
    }
}

fn eval_math_f64(v: Value) -> Result<Option<f64>> {
    if v == Value::Null {
        return Ok(None);
    }
    match eval_cast(v, DataType::Float64)? {
        Value::Null => Ok(None),
        Value::Float64(f) => Ok(Some(f.get())),
        other => Err(invalid(format!(
            "math function expects numeric argument, found {:?}",
            value_data_type(&other)
        ))),
    }
}

/// Executes a `SELECT` statement that uses computed expression features (`SELECT` without `FROM`,
/// `SelectItem::Expr`, or computed `WHERE`/`HAVING` expressions).
pub(crate) fn exec_select_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    let _clock = StatementClockGuard::enter();
    if select.from.is_none() {
        return exec_select_no_from(select);
    }
    if let Some(rs) = super::fts_pushdown::try_exec_fts_select(reader, select)? {
        return Ok(rs);
    }

    let is_agg = !select.group_by.is_empty()
        || select.having.is_some()
        || select.items.iter().any(|it| match it {
            SelectItem::Agg { .. } => true,
            SelectItem::Expr { expr, .. } => expr_contains_agg(expr),
            _ => false,
        })
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Agg { .. } => true,
            OrderTarget::Expr(e) => expr_contains_agg(e),
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) => false,
        });

    if is_agg {
        exec_agg_with_exprs(reader, select, exec_plain)
    } else {
        exec_scan_with_exprs(reader, select, exec_plain)
    }
}

/// Attempts to stream a non-aggregate expression `SELECT` directly through the vectorized
/// batch evaluator without materializing the full result set. Returns `Ok(None)` when the query
/// requires aggregation, JSON subcolumn pushdown, or row-level fallback.
pub(crate) fn try_stream_select_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    sink: &mut impl FnMut(super::StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    if select.from.is_none() || !select.joins.is_empty() || select.distinct {
        return Ok(None);
    }
    let is_agg = !select.group_by.is_empty()
        || select.having.is_some()
        || select.items.iter().any(|it| match it {
            SelectItem::Agg { .. } => true,
            SelectItem::Expr { expr, .. } => expr_contains_agg(expr),
            _ => false,
        })
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Agg { .. } => true,
            OrderTarget::Expr(e) => expr_contains_agg(e),
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) => false,
        });
    if is_agg || !select.order_by.is_empty() {
        return Ok(None);
    }
    if super::fts_pushdown::select_has_fts_expr(select) {
        return Ok(None);
    }
    if super::json_pushdown::try_plan_json_subcol_scan(reader, select, &[], &[]).is_some() {
        return Ok(None);
    }

    let Ok(scan_schema) = build_scan_schema(reader, select) else {
        return Ok(None);
    };
    if has_complex_outer_join(&select.joins, &scan_schema) {
        return Ok(None);
    }
    let (pushable_filter, post_filter) =
        split_pushable_filter_with_schema(select.filter.as_ref(), &scan_schema);
    let Ok((base_items, col_qualifiers, kept, schema)) =
        build_pruned_base(reader, select, post_filter.as_ref(), &[], true)
    else {
        return Ok(None);
    };
    let pushed_order = try_push_order_limit(select, post_filter.as_ref(), kept.as_deref(), &schema);
    let pushed_order_limit = pushed_order.is_some();

    let base_stmt = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: base_items,
        from: select.from.clone(),
        joins: select.joins.clone(),
        filter: pushable_filter,
        group_by: Vec::new(),
        having: None,
        order_by: pushed_order.unwrap_or_default(),
        limit: if pushed_order_limit {
            select.limit
        } else {
            None
        },
        offset: if pushed_order_limit {
            select.offset
        } else {
            None
        },
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    super::vec_expr::try_stream_scan_vectorized(
        reader,
        select,
        &base_stmt,
        post_filter.as_ref(),
        &col_qualifiers,
        pushed_order_limit,
        sink,
    )
}

fn exec_select_no_from(select: &SelectStmt) -> Result<ResultSet> {
    if !select.joins.is_empty() || !select.group_by.is_empty() || select.having.is_some() {
        return Err(invalid("JOIN, GROUP BY, and HAVING require a FROM clause"));
    }
    let no_col = |c: &ColRef| -> Result<Value> {
        Err(invalid(format!(
            "column {:?} requires a FROM clause",
            c.column
        )))
    };
    let no_agg = |f: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid(format!("aggregate {f:?} requires a FROM clause")))
    };
    if let Some(f) = &select.filter
        && !expect_bool_condition(eval_sql_expr(f, &no_col, &no_agg)?, "WHERE")?
    {
        let meta = infer_empty_meta(&select.items, &[], &[])?;
        return Ok(ResultSet::new(meta, Vec::new()));
    }
    let mut meta = infer_empty_meta(&select.items, &[], &[])?;
    let metered = crate::budget::metered();
    let mut row_guard = crate::budget::BudgetGuard::new();
    let mut row = Vec::with_capacity(select.items.len());
    for item in &select.items {
        crate::budget::check_cancel()?;
        let val = match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                return Err(invalid("SELECT * requires a FROM clause"));
            }
            SelectItem::Column { col, .. } => no_col(col)?,
            SelectItem::Agg { func, col, .. } => {
                let arg = col.clone().map(SqlExpr::Column);
                no_agg(*func, arg.as_ref())?
            }
            SelectItem::Expr { expr, .. } => eval_sql_expr(expr, &no_col, &no_agg)?,
        };
        if metered {
            row_guard.reserve(crate::budget::value_bytes(&val))?;
        }
        row.push(val);
    }
    let no_group = |_: &SqlExpr| -> Option<Value> { None };
    let eval_order_keys = select
        .order_by
        .iter()
        .any(|o| matches!(o.target, OrderTarget::Expr(_) | OrderTarget::Agg { .. }));
    let sort_keys = if eval_order_keys {
        Some(vec![eval_row_order_keys(
            &select.order_by,
            &row,
            &meta,
            &no_col,
            &no_agg,
            &no_group,
        )?])
    } else {
        None
    };
    let mut rows = vec![row];
    apply_post_ops_with_keys(
        &mut rows,
        sort_keys,
        &mut meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    rows_to_result_set(meta, rows)
}

fn exec_scan_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    if let Some(plan) = super::json_pushdown::try_plan_json_subcol_scan(reader, select, &[], &[]) {
        return exec_scan_with_json_pushdown(reader, select, &plan);
    }

    let scan_schema = build_scan_schema(reader, select)?;
    let (base_rs, col_qualifiers, post_filter, pushed_order_limit) =
        if has_complex_outer_join(&select.joins, &scan_schema) {
            let (rs, quals) = exec_joins_with_expr_on(reader, select, exec_plain)?;
            (rs, quals, select.filter.clone(), false)
        } else {
            let (pushable_filter, where_post) =
                split_pushable_filter_with_schema(select.filter.as_ref(), &scan_schema);
            let (base_joins, join_post) =
                split_complex_inner_join_on(select.from.as_ref(), &select.joins, &scan_schema);
            let post_filter = combine_sql_and(where_post.into_iter().chain(join_post).collect());

            let mut extra_cols = Vec::new();
            collect_order_by_cols(select, &mut extra_cols);
            let (base_items, col_qualifiers, kept, schema) =
                build_pruned_base(reader, select, post_filter.as_ref(), &extra_cols, true)?;

            let pushed_order =
                try_push_order_limit(select, post_filter.as_ref(), kept.as_deref(), &schema);
            let pushed_order_limit = pushed_order.is_some();

            let base_stmt = SelectStmt {
                ctes: Vec::new(),
                distinct: false,
                items: base_items,
                from: select.from.clone(),
                joins: base_joins,
                filter: pushable_filter,
                group_by: Vec::new(),
                having: None,
                order_by: pushed_order.unwrap_or_default(),
                limit: if pushed_order_limit {
                    select.limit
                } else {
                    None
                },
                offset: if pushed_order_limit {
                    select.offset
                } else {
                    None
                },
                limit_expr: None,
                offset_expr: None,
                unions: Vec::new(),
            };
            if let Some(rs) = super::vec_expr::try_exec_scan_vectorized(
                reader,
                select,
                &base_stmt,
                post_filter.as_ref(),
                &col_qualifiers,
                pushed_order_limit,
            )? {
                return Ok(rs);
            }
            (
                exec_plain(&base_stmt)?,
                col_qualifiers,
                post_filter,
                pushed_order_limit,
            )
        };
    let _t = rizzdb_core::profile::timer(rizzdb_core::profile::Phase::FilterProject);
    let base_cols = base_rs.columns().to_vec();
    if crate::budget::metered() {
        crate::budget::charge_checked(crate::budget::result_rows_bytes(&base_rs))?;
    }
    let base_rows = base_rs.to_rows();

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed here"))
    };
    let no_group = |_: &SqlExpr| -> Option<Value> { None };

    let mut meta = infer_empty_meta(&select.items, &base_cols, &col_qualifiers)?;
    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let eval_order_keys = !pushed_order_limit && !select.order_by.is_empty();
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let metered = crate::budget::metered();
    let mut pending_bytes = 0usize;

    for row in &base_rows {
        crate::budget::check_cancel()?;
        let resolve_col = |c: &ColRef| -> Result<Value> {
            let idx = resolve_col_in_meta(c, &base_cols, &col_qualifiers)?;
            Ok(row[idx].clone())
        };
        if let Some(pf) = post_filter.as_ref()
            && !expect_bool_condition(eval_sql_expr(pf, &resolve_col, &no_agg)?, "WHERE")?
        {
            continue;
        }
        let mut out_row = Vec::new();
        for item in &select.items {
            match item {
                SelectItem::Wildcard => {
                    for val in row {
                        out_row.push(val.clone());
                    }
                }
                SelectItem::QualifiedWildcard(qual) => {
                    for (ci, val) in row.iter().enumerate() {
                        if col_qualifiers.get(ci).is_some_and(|q| q == qual) {
                            out_row.push(val.clone());
                        }
                    }
                }
                SelectItem::Column { col, .. } => {
                    let idx = resolve_col_in_meta(col, &base_cols, &col_qualifiers)?;
                    out_row.push(row[idx].clone());
                }
                SelectItem::Agg { .. } => {
                    return Err(invalid("unexpected aggregate in non-aggregate query"));
                }
                SelectItem::Expr { expr, .. } => {
                    let val = eval_sql_expr(expr, &resolve_col, &no_agg)?;
                    out_row.push(val);
                }
            }
        }
        let order_key = if eval_order_keys {
            Some(eval_row_order_keys(
                &select.order_by,
                &out_row,
                &meta,
                &resolve_col,
                &no_agg,
                &no_group,
            )?)
        } else {
            None
        };
        if metered {
            pending_bytes += std::mem::size_of::<Vec<Value>>()
                + out_row
                    .iter()
                    .map(crate::budget::value_bytes)
                    .sum::<usize>();
            if let Some(ref key) = order_key {
                pending_bytes += std::mem::size_of::<Vec<Value>>()
                    + key.iter().map(crate::budget::value_bytes).sum::<usize>();
            }
            if pending_bytes >= 64 * 1024 {
                crate::budget::charge_checked(pending_bytes)?;
                pending_bytes = 0;
            }
        }
        if let Some(key) = order_key {
            sort_keys.push(key);
        }
        out_rows.push(out_row);
    }
    if metered && pending_bytes > 0 {
        crate::budget::charge_checked(pending_bytes)?;
    }

    if !pushed_order_limit {
        validate_distinct_order_by(select, &meta)?;
        apply_post_ops_with_keys(
            &mut out_rows,
            eval_order_keys.then_some(sort_keys),
            &mut meta,
            &select.order_by,
            select.distinct,
            select.offset.unwrap_or(0),
            select.limit,
        )?;
    }
    rows_to_result_set(meta, out_rows)
}

pub(super) enum ExprAggState {
    Count(i64),
    CountDistinct(HashSet<SqlSetValue>),
    Sum {
        distinct: Option<HashSet<SqlSetValue>>,
        acc: Option<Value>,
    },
    Avg {
        distinct: Option<HashSet<SqlSetValue>>,
        acc: rizzdb_core::AvgAcc,
    },
    Extreme {
        is_min: bool,
        best: Option<Value>,
    },
    StringAgg {
        distinct: Option<HashSet<String>>,
        buf: Option<String>,
    },
}

impl ExprAggState {
    pub(super) fn new(spec: &AggSpec) -> Self {
        match spec {
            AggSpec::Std(AggFunc::Count, _) => Self::Count(0),
            AggSpec::Std(AggFunc::CountDistinct, _) => Self::CountDistinct(HashSet::new()),
            AggSpec::Std(AggFunc::Sum, _) => Self::Sum {
                distinct: None,
                acc: None,
            },
            AggSpec::Std(AggFunc::SumDistinct, _) => Self::Sum {
                distinct: Some(HashSet::new()),
                acc: None,
            },
            AggSpec::Std(AggFunc::Avg, _) => Self::Avg {
                distinct: None,
                acc: rizzdb_core::AvgAcc::default(),
            },
            AggSpec::Std(AggFunc::AvgDistinct, _) => Self::Avg {
                distinct: Some(HashSet::new()),
                acc: rizzdb_core::AvgAcc::default(),
            },
            AggSpec::Std(AggFunc::Min, _) => Self::Extreme {
                is_min: true,
                best: None,
            },
            AggSpec::Std(AggFunc::Max, _) => Self::Extreme {
                is_min: false,
                best: None,
            },
            AggSpec::StringAgg { distinct, .. } => Self::StringAgg {
                distinct: distinct.then(HashSet::new),
                buf: None,
            },
        }
    }

    pub(super) fn push_star(&mut self) {
        if let Self::Count(n) = self {
            *n += 1;
        }
    }

    pub(super) fn push(&mut self, val: Value) -> Result<()> {
        if val == Value::Null {
            return Ok(());
        }
        match self {
            Self::Count(n) => {
                *n += 1;
            }
            Self::CountDistinct(set) => {
                let bytes = if crate::budget::metered() {
                    crate::budget::value_bytes(&val) + 16
                } else {
                    0
                };
                if set.insert(SqlSetValue(val)) && bytes > 0 {
                    crate::budget::charge_checked(bytes)?;
                }
            }
            Self::Sum { distinct, acc } => {
                if let Some(set) = distinct {
                    let bytes = if crate::budget::metered() {
                        crate::budget::value_bytes(&val) + 16
                    } else {
                        0
                    };
                    if !set.insert(SqlSetValue(val.clone())) {
                        return Ok(());
                    }
                    if bytes > 0 {
                        crate::budget::charge_checked(bytes)?;
                    }
                }
                *acc = Some(Value::sum_accum(acc.take(), &val)?);
            }
            Self::Avg { distinct, acc } => {
                if let Some(set) = distinct {
                    let bytes = if crate::budget::metered() {
                        crate::budget::value_bytes(&val) + 16
                    } else {
                        0
                    };
                    if !set.insert(SqlSetValue(val.clone())) {
                        return Ok(());
                    }
                    if bytes > 0 {
                        crate::budget::charge_checked(bytes)?;
                    }
                }
                acc.push(&val)?;
            }
            Self::Extreme { is_min, best } => match best {
                None => *best = Some(val),
                Some(cur) => {
                    let ord = safe_sql_cmp(&val, cur)?.ok_or_else(|| {
                        invalid("MIN/MAX expression produced non-comparable values")
                    })?;
                    let replace = if *is_min {
                        ord == Ordering::Less
                    } else {
                        ord == Ordering::Greater
                    };
                    if replace {
                        *cur = val;
                    }
                }
            },
            Self::StringAgg { .. } => {
                return Err(invalid("STRING_AGG requires value and delimiter arguments"));
            }
        }
        Ok(())
    }

    pub(super) fn push_string_agg(&mut self, val: Value, delim: Value) -> Result<()> {
        let Self::StringAgg { distinct, buf } = self else {
            return Err(invalid("push_string_agg called on non-STRING_AGG state"));
        };
        if val == Value::Null {
            return Ok(());
        }
        let s = match val {
            Value::Text(t) => t.to_string(),
            other => other.format_text().ok_or_else(|| {
                invalid(format!(
                    "STRING_AGG cannot convert {:?} to Text",
                    value_data_type(&other)
                ))
            })?,
        };
        let d = match delim {
            Value::Null => None,
            Value::Text(t) => Some(t.to_string()),
            other => Some(other.format_text().ok_or_else(|| {
                invalid(format!(
                    "STRING_AGG delimiter cannot convert {:?} to Text",
                    value_data_type(&other)
                ))
            })?),
        };
        let metered = crate::budget::metered();
        if let Some(set) = distinct {
            if !set.insert(s.clone()) {
                return Ok(());
            }
            if metered {
                crate::budget::charge_checked(s.len() + 40)?;
            }
        }
        match buf {
            None => {
                if s.len() > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: s.len(),
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                if metered {
                    crate::budget::charge_checked(s.len())?;
                }
                *buf = Some(s);
            }
            Some(out) => {
                let d_len = d.as_deref().map_or(0, str::len);
                let added = d_len.saturating_add(s.len());
                let projected = out.len().saturating_add(added);
                if projected > MAX_SCALAR_STRING_BYTES {
                    return Err(Error::MemoryBudgetExceeded {
                        used: projected,
                        budget: MAX_SCALAR_STRING_BYTES,
                    });
                }
                if metered && added > 0 {
                    crate::budget::charge_checked(added)?;
                }
                if let Some(dl) = d {
                    out.push_str(&dl);
                }
                out.push_str(&s);
            }
        }
        Ok(())
    }

    pub(super) fn finish(self) -> Result<Value> {
        match self {
            Self::Count(n) => Ok(Value::Int64(n)),
            Self::CountDistinct(set) => {
                Ok(Value::Int64(i64::try_from(set.len()).unwrap_or(i64::MAX)))
            }
            Self::Sum { acc, .. } => Ok(acc.unwrap_or(Value::Null)),
            Self::Avg { acc, .. } => acc.finish(),
            Self::Extreme { best, .. } => Ok(best.unwrap_or(Value::Null)),
            Self::StringAgg { buf, .. } => Ok(buf.map_or(Value::Null, |s| Value::text(&s))),
        }
    }
}

pub(super) fn default_agg_type(func: AggFunc) -> DataType {
    match func {
        AggFunc::Count | AggFunc::CountDistinct => DataType::Int64,
        AggFunc::Avg | AggFunc::AvgDistinct => DataType::Float64,
        _ => DataType::Int64,
    }
}

fn collect_select_aggs(select: &SelectStmt) -> Result<Vec<AggSpec>> {
    // Collect every aggregate call referenced in SELECT items, HAVING, and ORDER BY.
    let mut aggs: Vec<AggSpec> = Vec::new();
    for item in &select.items {
        match item {
            SelectItem::Agg { func, col, .. } => {
                let k = AggSpec::Std(*func, col.clone().map(SqlExpr::Column));
                if !aggs.contains(&k) {
                    aggs.push(k);
                }
            }
            SelectItem::Expr { expr, .. } => collect_aggs(expr, &mut aggs)?,
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                return Err(invalid("SELECT * cannot be used with aggregates"));
            }
            SelectItem::Column { .. } => {}
        }
    }
    if let Some(h) = &select.having {
        collect_aggs(h, &mut aggs)?;
    }
    for o in &select.order_by {
        match &o.target {
            OrderTarget::Agg { func, col } => {
                let expr = SqlExpr::Agg {
                    func: *func,
                    arg: col.clone().map(|c| Box::new(SqlExpr::Column(c))),
                };
                collect_aggs(&expr, &mut aggs)?;
            }
            OrderTarget::Expr(e) => {
                collect_aggs(e, &mut aggs)?;
            }
            OrderTarget::Col(_) | OrderTarget::Ordinal(_) => {}
        }
    }
    Ok(aggs)
}

pub(super) fn exec_agg_widening(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    let aggs = collect_select_aggs(select)?;
    exec_agg_from_rows(reader, select, &aggs, exec_plain)
}

fn exec_agg_with_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    let aggs = collect_select_aggs(select)?;

    let all_plain_aggs = aggs.iter().all(|spec| {
        matches!(
            spec,
            AggSpec::Std(_, None) | AggSpec::Std(_, Some(SqlExpr::Column(_)))
        )
    });
    let all_plain_group_by = select.group_by.iter().all(|g| {
        matches!(g, SqlExpr::Column(c) if !(c.table.is_none() && select.items.iter().any(|it| matches!(
            it,
            SelectItem::Expr { alias: Some(a), .. }
                | SelectItem::Column { alias: Some(a), .. }
                if *a == c.column
        ))))
    });
    if !all_plain_aggs
        || !all_plain_group_by
        || select.filter.as_ref().is_some_and(expr_needs_row_eval)
        || select
            .joins
            .iter()
            .any(|j| j.on.as_ref().is_some_and(expr_needs_row_eval))
        || select_has_non_coercible_mixed_cmp(reader, select)
    {
        return exec_agg_from_rows(reader, select, &aggs, exec_plain);
    }

    let mut base_items: Vec<SelectItem> = Vec::new();
    for g in &select.group_by {
        let SqlExpr::Column(col) = g else {
            unreachable!("checked all_plain_group_by");
        };
        base_items.push(SelectItem::Column {
            col: col.clone(),
            alias: None,
        });
    }
    for spec in &aggs {
        let AggSpec::Std(func, arg) = spec else {
            unreachable!("checked all_plain_aggs");
        };
        let col = match arg {
            None => None,
            Some(SqlExpr::Column(c)) => Some(c.clone()),
            Some(_) => unreachable!("checked all_plain_aggs"),
        };
        base_items.push(SelectItem::Agg {
            func: *func,
            col,
            alias: None,
        });
    }
    if base_items.is_empty() {
        base_items.push(SelectItem::Agg {
            func: AggFunc::Count,
            col: None,
            alias: None,
        });
    }

    let base_stmt = SelectStmt {
        ctes: Vec::new(),
        distinct: false,
        items: base_items,
        from: select.from.clone(),
        joins: select.joins.clone(),
        filter: select.filter.clone(),
        group_by: select.group_by.clone(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        unions: Vec::new(),
    };
    let base_rs = match exec_plain(&base_stmt) {
        Ok(rs) => rs,
        Err(Error::NumericOverflow)
            if aggs
                .iter()
                .any(|s| matches!(s, AggSpec::Std(AggFunc::Sum | AggFunc::SumDistinct, _))) =>
        {
            return exec_agg_from_rows(reader, select, &aggs, exec_plain);
        }
        Err(e) => return Err(e),
    };
    let base_cols = base_rs.columns().to_vec();
    let base_rows = base_rs.to_rows();

    let effective_group_by = qualify_group_by_for_join(reader, select, &select.group_by);
    finish_agg_rows(select, &aggs, &base_cols, &base_rows, &effective_group_by)
}

fn qualify_group_by_for_join(
    reader: &impl Reader,
    select: &SelectStmt,
    group_by: &[SqlExpr],
) -> Vec<SqlExpr> {
    if select.joins.is_empty() {
        return group_by.to_vec();
    }
    let mut scope_cols: Vec<(String, String)> = Vec::new();
    for tr in select
        .from
        .iter()
        .chain(select.joins.iter().map(|j| &j.table))
    {
        let qual = tr.alias.as_deref().unwrap_or(tr.name.as_str()).to_owned();
        if let Ok(tid) = reader.table_id(&tr.name)
            && let Ok(def) = reader.table_def(tid)
        {
            for col in &def.columns {
                scope_cols.push((qual.clone(), col.name.clone()));
            }
        }
    }
    group_by
        .iter()
        .map(|g| {
            if let SqlExpr::Column(col) = g
                && col.table.is_none()
            {
                let mut hit: Option<&str> = None;
                let mut count = 0usize;
                for (q, name) in &scope_cols {
                    if *name == col.column {
                        hit = Some(q.as_str());
                        count += 1;
                    }
                }
                if count == 1
                    && let Some(q) = hit
                {
                    return SqlExpr::Column(ColRef {
                        table: Some(q.to_owned()),
                        column: col.column.clone(),
                    });
                }
            }
            g.clone()
        })
        .collect()
}

pub(super) fn expand_group_by_aliases(
    select: &SelectStmt,
    scan_cols: &[(String, DataType)],
    col_qualifiers: &[String],
) -> Vec<SqlExpr> {
    select
        .group_by
        .iter()
        .map(|g| {
            if let SqlExpr::Column(col) = g
                && col.table.is_none()
            {
                match resolve_col_in_meta(col, scan_cols, col_qualifiers) {
                    Ok(idx) => {
                        if let Some(q) = col_qualifiers.get(idx)
                            && !q.is_empty()
                        {
                            return SqlExpr::Column(ColRef {
                                table: Some(q.clone()),
                                column: col.column.clone(),
                            });
                        }
                    }
                    Err(_) => {
                        let matches: Vec<&SelectItem> = select
                            .items
                            .iter()
                            .filter(|it| match it {
                                SelectItem::Column { alias: Some(a), .. }
                                | SelectItem::Expr { alias: Some(a), .. } => *a == col.column,
                                _ => false,
                            })
                            .collect();
                        if let [item] = matches.as_slice() {
                            match item {
                                SelectItem::Column { col: c, .. } => {
                                    if c.table.is_none()
                                        && let Ok(idx) =
                                            resolve_col_in_meta(c, scan_cols, col_qualifiers)
                                        && let Some(q) = col_qualifiers.get(idx)
                                        && !q.is_empty()
                                    {
                                        return SqlExpr::Column(ColRef {
                                            table: Some(q.clone()),
                                            column: c.column.clone(),
                                        });
                                    }
                                    return SqlExpr::Column(c.clone());
                                }
                                SelectItem::Expr { expr, .. } if !expr_contains_agg(expr) => {
                                    return expr.clone();
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            g.clone()
        })
        .collect()
}

fn exec_scan_with_json_pushdown(
    reader: &impl Reader,
    select: &SelectStmt,
    plan: &super::json_pushdown::JsonSubcolPlan,
) -> Result<ResultSet> {
    super::record_analyze_plan(plan.plan_line());
    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed here"))
    };
    let mut meta = infer_empty_meta(&select.items, &plan.needed_meta, &plan.needed_quals)?;

    // Fast path: ordered-index (or PK) walk intersected with `JsonBitmap` already selected the
    // exact `[offset..offset+limit]` rows in `ORDER BY` order — reuse any index-covered columns
    // directly from the walk tuples and fetch only the remaining columns for those rows!
    if let Some(ref top_n) = plan.ordered_top_n {
        if top_n.page_ids.is_empty() {
            return Ok(ResultSet::new(meta, Vec::new()));
        }
        crate::budget::check_cancel()?;
        let has_tuples = top_n.covered_tuples.len() == top_n.page_ids.len();
        let mut fetch_set: std::collections::BTreeSet<rizzdb_core::ColumnId> =
            std::collections::BTreeSet::new();
        for &cid in &plan.needed_cols {
            if !(has_tuples && top_n.covered_cols.contains(&cid)) {
                fetch_set.insert(cid);
            }
        }
        for jp in &plan.json_projs {
            fetch_set.insert(jp.column);
        }
        let fetch_cols: Vec<rizzdb_core::ColumnId> = fetch_set.into_iter().collect();
        let (batch_opt, id_to_row) = if fetch_cols.is_empty() {
            (None, HashMap::new())
        } else {
            let mut sorted_ids = top_n.page_ids.clone();
            sorted_ids.sort_unstable();
            sorted_ids.dedup();
            let batch = reader.fetch_rows_columns(plan.table_id, &sorted_ids, &fetch_cols)?;
            crate::budget::charge_batch(&batch);
            crate::budget::check()?;
            let map: HashMap<rizzdb_core::RowId, usize> = batch
                .row_ids
                .iter()
                .enumerate()
                .map(|(i, &id)| (id, i))
                .collect();
            (Some(batch), map)
        };
        enum ColSource {
            Tuple(usize),
            Batch(usize),
        }
        let needed_src: Vec<ColSource> = plan
            .needed_cols
            .iter()
            .map(|c| {
                if has_tuples && let Some(tp) = top_n.covered_cols.iter().position(|cc| cc == c) {
                    ColSource::Tuple(tp)
                } else {
                    ColSource::Batch(
                        fetch_cols
                            .binary_search(c)
                            .expect("uncovered col in fetch_cols"),
                    )
                }
            })
            .collect();
        let json_proj_src: Vec<usize> = plan
            .json_projs
            .iter()
            .map(|jp| {
                fetch_cols
                    .binary_search(&jp.column)
                    .expect("json proj col in fetch_cols")
            })
            .collect();

        let metered = crate::budget::metered();
        let mut pending_bytes = 0usize;
        let mut out_rows: Vec<Vec<Value>> = Vec::with_capacity(top_n.page_ids.len());
        for (pos, &row_id) in top_n.page_ids.iter().enumerate() {
            if pos & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            let batch_ri = if batch_opt.is_some() {
                let Some(&ri) = id_to_row.get(&row_id) else {
                    continue;
                };
                Some(ri)
            } else {
                None
            };
            let get_needed = |idx: usize| -> Value {
                match needed_src[idx] {
                    ColSource::Tuple(tp) => top_n.covered_tuples[pos][tp].clone(),
                    ColSource::Batch(bp) => batch_opt.as_ref().expect("batch present").columns[bp]
                        .get(batch_ri.expect("batch row present")),
                }
            };
            let resolve_col = |c: &ColRef| -> Result<Value> {
                let idx = resolve_col_in_meta(c, &plan.needed_meta, &plan.needed_quals)?;
                Ok(get_needed(idx))
            };
            let resolve_json = |e: &SqlExpr| -> Option<Value> {
                let col_idx = plan.match_json_proj_col(e)?;
                let proj_idx = col_idx - plan.needed_cols.len();
                let jp = &plan.json_projs[proj_idx];
                let b = batch_opt.as_ref().expect("batch present for json_projs");
                let ri = batch_ri.expect("batch row present for json_projs");
                let val = match b.columns[json_proj_src[proj_idx]].get(ri) {
                    Value::Json(j) => {
                        rizzdb_core::json_extract_normalized_typed(&j, &jp.path, jp.target_type)
                            .unwrap_or(Value::Null)
                    }
                    _ => Value::Null,
                };
                Some(val)
            };
            let mut out_row = Vec::new();
            for item in &select.items {
                match item {
                    SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                        for ci in 0..needed_src.len() {
                            out_row.push(get_needed(ci));
                        }
                    }
                    SelectItem::Column { col, .. } => {
                        let idx = resolve_col_in_meta(col, &plan.needed_meta, &plan.needed_quals)?;
                        out_row.push(get_needed(idx));
                    }
                    SelectItem::Agg { .. } => {
                        return Err(invalid("unexpected aggregate in non-aggregate query"));
                    }
                    SelectItem::Expr { expr, .. } => {
                        let val = eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_json)?;
                        out_row.push(val);
                    }
                }
            }
            if metered {
                pending_bytes += std::mem::size_of::<Vec<Value>>()
                    + out_row
                        .iter()
                        .map(crate::budget::value_bytes)
                        .sum::<usize>();
                if pending_bytes >= 64 * 1024 {
                    crate::budget::charge_checked(pending_bytes)?;
                    pending_bytes = 0;
                }
            }
            out_rows.push(out_row);
        }
        if metered && pending_bytes > 0 {
            crate::budget::charge_checked(pending_bytes)?;
        }
        reconcile_result_columns(&mut meta, &mut out_rows)?;
        return rows_to_result_set(meta, out_rows);
    }

    let eval_order_keys = !select.order_by.is_empty();
    let early_stop_at = if !eval_order_keys && !select.distinct {
        select
            .limit
            .map(|l| select.offset.unwrap_or(0).saturating_add(l))
    } else {
        None
    };

    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let metered = crate::budget::metered();
    let mut pending_bytes = 0usize;

    if early_stop_at != Some(0) {
        let stream = plan.open_batches(reader, early_stop_at)?;
        'batches: for batch_res in stream {
            crate::budget::check_cancel()?;
            let batch = batch_res?;
            let n = batch.len();
            for ri in 0..n {
                if ri & 0x3ff == 0 {
                    crate::budget::check_cancel()?;
                }
                let resolve_col = |c: &ColRef| -> Result<Value> {
                    let idx = resolve_col_in_meta(c, &plan.needed_meta, &plan.needed_quals)?;
                    Ok(batch.columns[idx].get(ri))
                };
                let resolve_json = |e: &SqlExpr| -> Option<Value> {
                    plan.match_json_proj_col(e)
                        .map(|col_idx| batch.columns[col_idx].get(ri))
                };
                if let Some(pf) = plan.post_filter.as_ref()
                    && !expect_bool_condition(
                        eval_sql_expr_with(pf, &resolve_col, &no_agg, &resolve_json)?,
                        "WHERE",
                    )?
                {
                    continue;
                }
                let mut out_row = Vec::new();
                for item in &select.items {
                    match item {
                        SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                            for ci in 0..plan.needed_meta.len() {
                                out_row.push(batch.columns[ci].get(ri));
                            }
                        }
                        SelectItem::Column { col, .. } => {
                            let idx =
                                resolve_col_in_meta(col, &plan.needed_meta, &plan.needed_quals)?;
                            out_row.push(batch.columns[idx].get(ri));
                        }
                        SelectItem::Agg { .. } => {
                            return Err(invalid("unexpected aggregate in non-aggregate query"));
                        }
                        SelectItem::Expr { expr, .. } => {
                            let val =
                                eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_json)?;
                            out_row.push(val);
                        }
                    }
                }
                let order_key = if eval_order_keys {
                    Some(eval_row_order_keys(
                        &select.order_by,
                        &out_row,
                        &meta,
                        &resolve_col,
                        &no_agg,
                        &resolve_json,
                    )?)
                } else {
                    None
                };
                if metered {
                    pending_bytes += std::mem::size_of::<Vec<Value>>()
                        + out_row
                            .iter()
                            .map(crate::budget::value_bytes)
                            .sum::<usize>();
                    if let Some(ref key) = order_key {
                        pending_bytes += std::mem::size_of::<Vec<Value>>()
                            + key.iter().map(crate::budget::value_bytes).sum::<usize>();
                    }
                    if pending_bytes >= 64 * 1024 {
                        crate::budget::charge_checked(pending_bytes)?;
                        pending_bytes = 0;
                    }
                }
                if let Some(key) = order_key {
                    sort_keys.push(key);
                }
                out_rows.push(out_row);
                if early_stop_at.is_some_and(|stop| out_rows.len() >= stop) {
                    break 'batches;
                }
            }
        }
    }
    if metered && pending_bytes > 0 {
        crate::budget::charge_checked(pending_bytes)?;
    }

    validate_distinct_order_by(select, &meta)?;
    apply_post_ops_with_keys(
        &mut out_rows,
        eval_order_keys.then_some(sort_keys),
        &mut meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    rows_to_result_set(meta, out_rows)
}

fn exec_agg_from_rows(
    reader: &impl Reader,
    select: &SelectStmt,
    aggs: &[AggSpec],
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<ResultSet> {
    let std_aggs: Option<Vec<(AggFunc, Option<SqlExpr>)>> = aggs
        .iter()
        .map(|s| match s {
            AggSpec::Std(f, a) => Some((*f, a.clone())),
            AggSpec::StringAgg { .. } => None,
        })
        .collect();

    if select.joins.is_empty()
        && let Some(ref std) = std_aggs
        && let Some(from) = &select.from
        && from.subquery.is_none()
        && let Ok(tid) = reader.table_id(&from.name)
        && let Ok(def) = reader.table_def(tid)
    {
        let full_quals: Vec<String> = build_scan_schema(reader, select)?
            .into_iter()
            .map(|(q, _, _)| q)
            .collect();
        let full_meta: Vec<(String, DataType)> = def
            .live_columns()
            .map(|(_, c)| (c.name.clone(), c.data_type))
            .collect();
        let effective_group_by = expand_group_by_aliases(select, &full_meta, &full_quals);
        if let Some(plan) = super::json_pushdown::try_plan_json_subcol_scan(
            reader,
            select,
            std,
            &effective_group_by,
        ) {
            return exec_agg_with_json_pushdown(reader, select, aggs, &effective_group_by, &plan);
        }
    }

    let scan_schema = build_scan_schema(reader, select)?;
    let (base_rs, col_qualifiers, post_filter) =
        if has_complex_outer_join(&select.joins, &scan_schema) {
            let (rs, quals) = exec_joins_with_expr_on(reader, select, exec_plain)?;
            (rs, quals, select.filter.clone())
        } else {
            let (pushable_filter, where_post) =
                split_pushable_filter_with_schema(select.filter.as_ref(), &scan_schema);
            let (base_joins, join_post) =
                split_complex_inner_join_on(select.from.as_ref(), &select.joins, &scan_schema);
            let post_filter = combine_sql_and(where_post.into_iter().chain(join_post).collect());

            let mut extra_cols: Vec<ColRef> = Vec::new();
            for expr in &select.group_by {
                collect_expr_cols(expr, &mut extra_cols);
            }
            for spec in aggs {
                match spec {
                    AggSpec::Std(_, Some(expr)) => collect_expr_cols(expr, &mut extra_cols),
                    AggSpec::Std(_, None) => {}
                    AggSpec::StringAgg { expr, delim, .. } => {
                        collect_expr_cols(expr, &mut extra_cols);
                        collect_expr_cols(delim, &mut extra_cols);
                    }
                }
            }
            let (base_items, col_qualifiers, _, _) =
                build_pruned_base(reader, select, post_filter.as_ref(), &extra_cols, false)?;

            let base_stmt = SelectStmt {
                ctes: Vec::new(),
                distinct: false,
                items: base_items,
                from: select.from.clone(),
                joins: base_joins,
                filter: pushable_filter,
                group_by: Vec::new(),
                having: None,
                order_by: Vec::new(),
                limit: None,
                offset: None,
                limit_expr: None,
                offset_expr: None,
                unions: Vec::new(),
            };
            if let Some(ref std) = std_aggs {
                match super::vec_expr::try_exec_agg_vectorized(
                    reader,
                    select,
                    &base_stmt,
                    post_filter.as_ref(),
                    std,
                    &col_qualifiers,
                ) {
                    Ok(Some(rs)) => return Ok(rs),
                    Ok(None) => {}
                    Err(Error::NumericOverflow)
                        if std
                            .iter()
                            .any(|(f, _)| matches!(f, AggFunc::Sum | AggFunc::SumDistinct)) => {}
                    Err(e) => return Err(e),
                }
            }
            (exec_plain(&base_stmt)?, col_qualifiers, post_filter)
        };
    let _t = rizzdb_core::profile::timer(rizzdb_core::profile::Phase::Aggregate);
    let scan_cols = base_rs.columns().to_vec();
    if crate::budget::metered() {
        crate::budget::charge_checked(crate::budget::result_rows_bytes(&base_rs))?;
    }
    let scan_rows = base_rs.to_rows();

    let effective_group_by = expand_group_by_aliases(select, &scan_cols, &col_qualifiers);

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("nested aggregate functions are not allowed"))
    };

    let mut group_map: HashMap<Vec<SqlSetValue>, usize> = HashMap::new();
    let mut groups: Vec<(Vec<Value>, Vec<ExprAggState>)> = Vec::new();
    let metered = crate::budget::metered();
    let mut agg_guard = crate::budget::BudgetGuard::new();
    let mut pending_bytes = 0usize;

    for row in &scan_rows {
        crate::budget::check_cancel()?;
        let resolve_col = |c: &ColRef| -> Result<Value> {
            let idx = resolve_col_in_meta(c, &scan_cols, &col_qualifiers)?;
            Ok(row[idx].clone())
        };
        if let Some(pf) = post_filter.as_ref()
            && !expect_bool_condition(eval_sql_expr(pf, &resolve_col, &no_agg)?, "WHERE")?
        {
            continue;
        }
        let mut key = Vec::with_capacity(effective_group_by.len());
        let mut key_set = Vec::with_capacity(effective_group_by.len());
        for g in &effective_group_by {
            let v = eval_sql_expr(g, &resolve_col, &no_agg)?;
            if matches!(v, Value::Json(_)) {
                return Err(invalid("GROUP BY on Json"));
            }
            key_set.push(SqlSetValue(v.clone()));
            key.push(v);
        }
        let gid = match group_map.get(&key_set) {
            Some(&id) => id,
            None => {
                let id = groups.len();
                let states = aggs.iter().map(ExprAggState::new).collect();
                if metered {
                    let kb: usize = key.iter().map(crate::budget::value_bytes).sum();
                    pending_bytes += crate::budget::GROUP_BYTES + kb * 2 + aggs.len() * 64;
                    if pending_bytes >= 64 * 1024 {
                        agg_guard.reserve(pending_bytes)?;
                        pending_bytes = 0;
                    }
                }
                group_map.insert(key_set, id);
                groups.push((key, states));
                id
            }
        };
        let states = &mut groups[gid].1;
        for (state, spec) in states.iter_mut().zip(aggs.iter()) {
            match spec {
                AggSpec::Std(_, None) => state.push_star(),
                AggSpec::Std(_, Some(expr)) => {
                    let v = eval_sql_expr(expr, &resolve_col, &no_agg)?;
                    state.push(v)?;
                }
                AggSpec::StringAgg { expr, delim, .. } => {
                    let v = eval_sql_expr(expr, &resolve_col, &no_agg)?;
                    let d = eval_sql_expr(delim, &resolve_col, &no_agg)?;
                    state.push_string_agg(v, d)?;
                }
            }
        }
    }
    if metered && pending_bytes > 0 {
        agg_guard.reserve(pending_bytes)?;
    }

    if groups.is_empty() && effective_group_by.is_empty() {
        let states = aggs.iter().map(ExprAggState::new).collect();
        groups.push((Vec::new(), states));
    }

    let mut agg_rows: Vec<Vec<Value>> = Vec::with_capacity(groups.len());
    for (mut key, states) in groups {
        for state in states {
            key.push(state.finish()?);
        }
        agg_rows.push(key);
    }

    let agg_cols = build_agg_base_cols(
        &effective_group_by,
        aggs,
        &scan_cols,
        &col_qualifiers,
        &agg_rows,
    );

    finish_agg_rows(select, aggs, &agg_cols, &agg_rows, &effective_group_by)
}

pub(super) fn build_agg_base_cols(
    effective_group_by: &[SqlExpr],
    aggs: &[AggSpec],
    scan_cols: &[(String, DataType)],
    col_qualifiers: &[String],
    agg_rows: &[Vec<Value>],
) -> Vec<(String, DataType)> {
    let mut agg_cols: Vec<(String, DataType)> =
        Vec::with_capacity(effective_group_by.len() + aggs.len());
    for (gi, g) in effective_group_by.iter().enumerate() {
        if let SqlExpr::Column(c) = g
            && let Ok(idx) = resolve_col_in_meta(c, scan_cols, col_qualifiers)
        {
            agg_cols.push(scan_cols[idx].clone());
        } else {
            let dt = super::describe::infer_expr_type_in_meta(g, scan_cols, col_qualifiers)
                .unwrap_or(DataType::Int64);
            agg_cols.push((format!("group_{gi}"), dt));
        }
    }
    for (i, spec) in aggs.iter().enumerate() {
        let out_dt = match spec {
            AggSpec::Std(func, arg) => {
                let input_dt = arg.as_ref().and_then(|e| {
                    super::describe::infer_expr_type_in_meta(e, scan_cols, col_qualifiers)
                });
                super::describe::agg_output_type(*func, input_dt)
            }
            AggSpec::StringAgg { .. } => DataType::Text,
        };
        agg_cols.push((format!("agg_{i}"), out_dt));
    }
    for (ci, (_, dt)) in agg_cols.iter_mut().enumerate() {
        let mut obs: Option<DataType> = None;
        for r in agg_rows {
            if let Some(vdt) = value_data_type(&r[ci]) {
                obs = Some(match obs {
                    None => vdt,
                    Some(prev) => prev.common_type(vdt).unwrap_or(vdt),
                });
            }
        }
        if let Some(obs_dt) = obs
            && !agg_rows
                .iter()
                .all(|r| r[ci] == Value::Null || dt.admits(&r[ci]))
        {
            *dt = dt.common_type(obs_dt).unwrap_or(obs_dt);
        }
    }
    agg_cols
}

fn fold_common_dt(iter: impl IntoIterator<Item = Option<DataType>>) -> Option<DataType> {
    let mut acc: Option<DataType> = None;
    for dt in iter.into_iter().flatten() {
        acc = Some(match acc {
            None => dt,
            Some(prev) => prev.common_type(dt)?,
        });
    }
    acc
}

fn infer_agg_expr_dt(
    expr: &SqlExpr,
    effective_group_by: &[SqlExpr],
    aggs: &[AggSpec],
    base_cols: &[(String, DataType)],
) -> Option<DataType> {
    let gb_len = effective_group_by.len();
    if let Some(p) = effective_group_by
        .iter()
        .position(|g| group_expr_matches(expr, g))
    {
        return Some(base_cols[p].1);
    }
    match expr {
        SqlExpr::Column(col) => effective_group_by
            .iter()
            .position(|g| matches!(g, SqlExpr::Column(gc) if col_ref_matches(col, gc)))
            .map(|p| base_cols[p].1),
        SqlExpr::Literal(v) => value_data_type(v),
        SqlExpr::Agg { func, arg } => {
            let arg_expr = arg.as_deref().cloned();
            aggs.iter()
                .position(|s| matches!(s, AggSpec::Std(f, a) if f == func && a == &arg_expr))
                .map(|p| base_cols[gb_len + p].1)
                .or_else(|| Some(default_agg_type(*func)))
        }
        SqlExpr::Cmp(..)
        | SqlExpr::And(..)
        | SqlExpr::Or(..)
        | SqlExpr::Not(_)
        | SqlExpr::IsNull(_)
        | SqlExpr::Like { .. }
        | SqlExpr::InSubquery { .. }
        | SqlExpr::InSet { .. }
        | SqlExpr::Exists { .. } => Some(DataType::Bool),
        SqlExpr::Neg(a) => infer_agg_expr_dt(a, effective_group_by, aggs, base_cols),
        SqlExpr::BinOp(_, a, b) => fold_common_dt([
            infer_agg_expr_dt(a, effective_group_by, aggs, base_cols),
            infer_agg_expr_dt(b, effective_group_by, aggs, base_cols),
        ]),
        SqlExpr::Case {
            branches,
            else_expr,
            ..
        } => fold_common_dt(
            branches
                .iter()
                .map(|(_, t)| infer_agg_expr_dt(t, effective_group_by, aggs, base_cols))
                .chain(
                    else_expr
                        .as_deref()
                        .map(|e| infer_agg_expr_dt(e, effective_group_by, aggs, base_cols)),
                ),
        ),
        SqlExpr::Func { name, args } => match name.as_str() {
            "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" | "OCTET_LENGTH" | "POSITION"
            | "STRPOS" | "JSON_INT" => Some(DataType::Int64),
            "JSON_FLOAT" | "BM25" | "SQRT" | "POWER" | "POW" | "EXP" | "LN" => {
                Some(DataType::Float64)
            }
            "JSON_BOOL"
            | "IS_DISTINCT_FROM"
            | "IS_NOT_DISTINCT_FROM"
            | "PG_IS_TRUE"
            | "PG_IS_NOT_TRUE"
            | "PG_IS_FALSE"
            | "PG_IS_NOT_FALSE"
            | "PG_BETWEEN"
            | "PG_IN_LIST"
            | "PG_CMP_ANY_LIST"
            | "PG_CMP_ALL_LIST"
            | "PG_CMP_ANY_ARRAY"
            | "PG_CMP_ALL_ARRAY"
            | "PG_ANY_EQ"
            | "PG_REGEX_MATCH"
            | "PG_REGEX_IMATCH"
            | "FTS_MATCH"
            | "FTS_MATCH_COLS" => Some(DataType::Bool),
            "JSON_EXTRACT" | "JSON_FIELD" => Some(DataType::Json),
            "LOWER"
            | "UPPER"
            | "TRIM"
            | "LTRIM"
            | "RTRIM"
            | "BTRIM"
            | "SUBSTR"
            | "SUBSTRING"
            | "REPEAT"
            | "LEFT"
            | "RIGHT"
            | "REVERSE"
            | "REPLACE"
            | "CONCAT_WS"
            | "CONCAT"
            | "JSON_TEXT"
            | "JSON_FIELD_TEXT"
            | "STRING_AGG"
            | "STRING_AGG_DISTINCT" => Some(DataType::Text),
            "COALESCE" | "GREATEST" | "LEAST" => fold_common_dt(
                args.iter()
                    .map(|a| infer_agg_expr_dt(a, effective_group_by, aggs, base_cols)),
            ),
            "PG_CAST_NUMERIC" => DataType::decimal(38, 0).ok(),
            "ABS" | "NULLIF" => args
                .first()
                .and_then(|a| infer_agg_expr_dt(a, effective_group_by, aggs, base_cols)),
            _ => None,
        },
        SqlExpr::Cast { data_type, .. } => Some(*data_type),
        SqlExpr::ArraySubquery(_) => Some(DataType::Text),
        SqlExpr::Param(_) | SqlExpr::ScalarSubquery(_) => None,
    }
}

fn infer_agg_select_meta(
    items: &[SelectItem],
    effective_group_by: &[SqlExpr],
    aggs: &[AggSpec],
    base_cols: &[(String, DataType)],
) -> Vec<(String, DataType)> {
    let gb_len = effective_group_by.len();
    items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let dt = match it {
                SelectItem::Column { col, .. } => effective_group_by
                    .iter()
                    .position(|g| matches!(g, SqlExpr::Column(gc) if col_ref_matches(col, gc)))
                    .map_or(DataType::Int64, |p| base_cols[p].1),
                SelectItem::Agg { func, col, .. } => {
                    let arg = col.clone().map(SqlExpr::Column);
                    aggs.iter()
                        .position(|s| matches!(s, AggSpec::Std(f, a) if f == func && a == &arg))
                        .map_or_else(|| default_agg_type(*func), |p| base_cols[gb_len + p].1)
                }
                SelectItem::Expr { expr, .. } => {
                    infer_agg_expr_dt(expr, effective_group_by, aggs, base_cols)
                        .unwrap_or(DataType::Int64)
                }
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => DataType::Int64,
            };
            (select_item_name(it, i), dt)
        })
        .collect()
}

fn exec_agg_with_json_pushdown(
    reader: &impl Reader,
    select: &SelectStmt,
    aggs: &[AggSpec],
    effective_group_by: &[SqlExpr],
    plan: &super::json_pushdown::JsonSubcolPlan,
) -> Result<ResultSet> {
    super::record_analyze_plan(plan.plan_line());
    let stream = plan.open_batches(reader, None)?;

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("nested aggregate functions are not allowed"))
    };

    enum DirectSlot<'a> {
        BatchCol(usize),
        Expr(&'a SqlExpr),
    }
    fn resolve_direct<'a>(
        plan: &super::json_pushdown::JsonSubcolPlan,
        e: &'a SqlExpr,
    ) -> DirectSlot<'a> {
        if let Some(col_idx) = plan.match_json_proj_col(e) {
            return DirectSlot::BatchCol(col_idx);
        }
        if let SqlExpr::Column(c) = e
            && let Ok(col_idx) = resolve_col_in_meta(c, &plan.needed_meta, &plan.needed_quals)
        {
            return DirectSlot::BatchCol(col_idx);
        }
        DirectSlot::Expr(e)
    }
    let group_slots: Vec<DirectSlot<'_>> = effective_group_by
        .iter()
        .map(|e| resolve_direct(plan, e))
        .collect();
    let agg_slots: Vec<Option<DirectSlot<'_>>> = aggs
        .iter()
        .map(|spec| match spec {
            AggSpec::Std(_, arg) => arg.as_ref().map(|e| resolve_direct(plan, e)),
            AggSpec::StringAgg { .. } => unreachable!("json_pushdown only handles AggSpec::Std"),
        })
        .collect();

    let mut group_map: HashMap<Vec<SqlSetValue>, usize> = HashMap::new();
    let mut groups: Vec<(Vec<Value>, Vec<ExprAggState>)> = Vec::new();
    let mut key_buf: Vec<Value> = Vec::with_capacity(effective_group_by.len());
    let mut key_set_buf: Vec<SqlSetValue> = Vec::with_capacity(effective_group_by.len());
    let metered = crate::budget::metered();
    let mut agg_guard = crate::budget::BudgetGuard::new();
    let mut pending_bytes = 0usize;

    for batch_res in stream {
        crate::budget::check_cancel()?;
        let batch = batch_res?;
        let n = batch.len();
        for ri in 0..n {
            if ri & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            let resolve_col = |c: &ColRef| -> Result<Value> {
                let idx = resolve_col_in_meta(c, &plan.needed_meta, &plan.needed_quals)?;
                Ok(batch.columns[idx].get(ri))
            };
            let resolve_json = |e: &SqlExpr| -> Option<Value> {
                plan.match_json_proj_col(e)
                    .map(|col_idx| batch.columns[col_idx].get(ri))
            };
            if let Some(pf) = plan.post_filter.as_ref()
                && !expect_bool_condition(
                    eval_sql_expr_with(pf, &resolve_col, &no_agg, &resolve_json)?,
                    "WHERE",
                )?
            {
                continue;
            }
            key_buf.clear();
            key_set_buf.clear();
            for slot in &group_slots {
                let v = match slot {
                    DirectSlot::BatchCol(idx) => batch.columns[*idx].get(ri),
                    DirectSlot::Expr(g) => {
                        eval_sql_expr_with(g, &resolve_col, &no_agg, &resolve_json)?
                    }
                };
                if matches!(v, Value::Json(_)) {
                    return Err(invalid("GROUP BY on Json"));
                }
                key_set_buf.push(SqlSetValue(v.clone()));
                key_buf.push(v);
            }
            let gid = match group_map.get(&key_set_buf) {
                Some(&id) => id,
                None => {
                    let id = groups.len();
                    let states = aggs.iter().map(ExprAggState::new).collect();
                    let owned = key_buf.clone();
                    if metered {
                        let kb: usize = owned.iter().map(crate::budget::value_bytes).sum();
                        pending_bytes += crate::budget::GROUP_BYTES + kb * 2 + aggs.len() * 64;
                        if pending_bytes >= 64 * 1024 {
                            agg_guard.reserve(pending_bytes)?;
                            pending_bytes = 0;
                        }
                    }
                    group_map.insert(key_set_buf.clone(), id);
                    groups.push((owned, states));
                    id
                }
            };
            let states = &mut groups[gid].1;
            for (state, arg_slot) in states.iter_mut().zip(agg_slots.iter()) {
                match arg_slot {
                    None => state.push_star(),
                    Some(DirectSlot::BatchCol(idx)) => state.push(batch.columns[*idx].get(ri))?,
                    Some(DirectSlot::Expr(expr)) => {
                        let v = eval_sql_expr_with(expr, &resolve_col, &no_agg, &resolve_json)?;
                        state.push(v)?;
                    }
                }
            }
        }
    }
    if metered && pending_bytes > 0 {
        agg_guard.reserve(pending_bytes)?;
    }

    if groups.is_empty() && effective_group_by.is_empty() {
        let states = aggs.iter().map(ExprAggState::new).collect();
        groups.push((Vec::new(), states));
    }

    let mut agg_rows: Vec<Vec<Value>> = Vec::with_capacity(groups.len());
    for (mut key, states) in groups {
        for state in states {
            key.push(state.finish()?);
        }
        agg_rows.push(key);
    }

    let agg_cols = build_agg_base_cols(
        effective_group_by,
        aggs,
        &plan.needed_meta,
        &plan.needed_quals,
        &agg_rows,
    );

    finish_agg_rows(select, aggs, &agg_cols, &agg_rows, effective_group_by)
}

pub(super) fn group_expr_matches(a: &SqlExpr, b: &SqlExpr) -> bool {
    match (a, b) {
        (SqlExpr::Column(ca), SqlExpr::Column(cb)) => col_ref_matches(ca, cb),
        _ => a == b,
    }
}

/// Resolves column reference `c` against `effective_group_by`:
/// - When `c` is table-qualified and any `GROUP BY` column carries a qualifier, requires an exact
///   `(qualifier, column)` match so `b.x` never silently resolves to `a.x`.
/// - When `c` is unqualified and matches two distinct qualifiers in `effective_group_by`, returns
///   an ambiguity error instead of silently picking the first one.
fn resolve_grouped_col_idx(c: &ColRef, effective_group_by: &[SqlExpr]) -> Result<Option<usize>> {
    let any_qualified = effective_group_by
        .iter()
        .any(|g| matches!(g, SqlExpr::Column(gc) if gc.table.is_some()));
    if let Some(tbl) = &c.table {
        for (i, g) in effective_group_by.iter().enumerate() {
            if let SqlExpr::Column(gc) = g
                && gc.column == c.column
            {
                let matches = match &gc.table {
                    Some(gt) => gt == tbl,
                    None => !any_qualified,
                };
                if matches {
                    return Ok(Some(i));
                }
            }
        }
        return Ok(None);
    }
    let mut found: Option<(usize, Option<&str>)> = None;
    for (i, g) in effective_group_by.iter().enumerate() {
        if let SqlExpr::Column(gc) = g
            && gc.column == c.column
        {
            match found {
                None => found = Some((i, gc.table.as_deref())),
                Some((_, prev_tbl)) => {
                    if prev_tbl != gc.table.as_deref() {
                        return Err(invalid(format!("ambiguous column {:?}", c.column)));
                    }
                }
            }
        }
    }
    Ok(found.map(|(i, _)| i))
}

/// Validates that every column referenced outside aggregates in `expr` appears in
/// `effective_group_by` (or matches a SELECT output alias when allowed by `HAVING`/`ORDER BY`).
fn validate_grouped_expr(
    expr: &SqlExpr,
    effective_group_by: &[SqlExpr],
    select_items: &[SelectItem],
    allow_all_aliases: bool,
) -> Result<()> {
    if !matches!(expr, SqlExpr::Column(_))
        && effective_group_by
            .iter()
            .any(|g| group_expr_matches(expr, g))
    {
        return Ok(());
    }
    match expr {
        SqlExpr::Agg { .. }
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => Ok(()),
        SqlExpr::Column(c) => {
            if resolve_grouped_col_idx(c, effective_group_by)?.is_some() {
                return Ok(());
            }
            if c.table.is_none() {
                if allow_all_aliases {
                    let alias_hit = select_items
                        .iter()
                        .enumerate()
                        .any(|(i, it)| select_item_name(it, i) == c.column);
                    if alias_hit {
                        return Ok(());
                    }
                } else {
                    let group_alias_hit = select_items.iter().any(|it| {
                        matches!(
                            it,
                            SelectItem::Expr {
                                expr,
                                alias: Some(a)
                            } if *a == c.column
                                && effective_group_by
                                    .iter()
                                    .any(|g| group_expr_matches(expr, g))
                        )
                    });
                    if group_alias_hit {
                        return Ok(());
                    }
                }
            }
            Err(invalid(format!(
                "column {:?} must appear in GROUP BY",
                c.column
            )))
        }
        SqlExpr::BinOp(_, a, b)
        | SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b) => {
            validate_grouped_expr(a, effective_group_by, select_items, allow_all_aliases)?;
            validate_grouped_expr(b, effective_group_by, select_items, allow_all_aliases)
        }
        SqlExpr::Neg(a)
        | SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => {
            validate_grouped_expr(a, effective_group_by, select_items, allow_all_aliases)
        }
        SqlExpr::Like { expr, pattern, .. } => {
            validate_grouped_expr(expr, effective_group_by, select_items, allow_all_aliases)?;
            validate_grouped_expr(pattern, effective_group_by, select_items, allow_all_aliases)
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                validate_grouped_expr(op, effective_group_by, select_items, allow_all_aliases)?;
            }
            for (w, t) in branches {
                validate_grouped_expr(w, effective_group_by, select_items, allow_all_aliases)?;
                validate_grouped_expr(t, effective_group_by, select_items, allow_all_aliases)?;
            }
            if let Some(el) = else_expr {
                validate_grouped_expr(el, effective_group_by, select_items, allow_all_aliases)?;
            }
            Ok(())
        }
        SqlExpr::Func { name, args } => {
            if name == "STRING_AGG" || name == "STRING_AGG_DISTINCT" {
                return Ok(());
            }
            for a in args {
                validate_grouped_expr(a, effective_group_by, select_items, allow_all_aliases)?;
            }
            Ok(())
        }
    }
}

pub(super) fn finish_agg_rows(
    select: &SelectStmt,
    aggs: &[AggSpec],
    base_cols: &[(String, DataType)],
    base_rows: &[Vec<Value>],
    effective_group_by: &[SqlExpr],
) -> Result<ResultSet> {
    // Validate ungrouped column references up front so queries with 0 matching groups
    // (empty input or restrictive HAVING) still fail with the same error as non-empty ones.
    for item in &select.items {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                return Err(invalid("SELECT * cannot be used with aggregates"));
            }
            SelectItem::Column { col, .. } => {
                validate_grouped_expr(
                    &SqlExpr::Column(col.clone()),
                    effective_group_by,
                    &select.items,
                    false,
                )?;
            }
            SelectItem::Agg { .. } => {}
            SelectItem::Expr { expr, .. } => {
                validate_grouped_expr(expr, effective_group_by, &select.items, false)?;
            }
        }
    }
    if let Some(h) = &select.having {
        validate_grouped_expr(h, effective_group_by, &select.items, true)?;
    }
    for o in &select.order_by {
        match &o.target {
            OrderTarget::Expr(e) => {
                validate_grouped_expr(e, effective_group_by, &select.items, true)?;
            }
            OrderTarget::Col(c) => {
                validate_grouped_expr(
                    &SqlExpr::Column(c.clone()),
                    effective_group_by,
                    &select.items,
                    true,
                )?;
            }
            OrderTarget::Ordinal(_) | OrderTarget::Agg { .. } => {}
        }
    }

    let gb_len = effective_group_by.len();
    let eval_order_keys = !select.order_by.is_empty();
    let known_quals: Vec<&str> = select
        .from
        .iter()
        .map(|tr| tr.alias.as_deref().unwrap_or(tr.name.as_str()))
        .chain(
            select
                .joins
                .iter()
                .map(|j| j.table.alias.as_deref().unwrap_or(j.table.name.as_str())),
        )
        .collect();
    let metered = crate::budget::metered();
    let mut pending_bytes = 0usize;
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let mut out_rows: Vec<Vec<Value>> = Vec::new();
    let mut meta = infer_agg_select_meta(&select.items, effective_group_by, aggs, base_cols);

    for (row_idx, row) in base_rows.iter().enumerate() {
        if row_idx & 0x3f == 0 {
            crate::budget::check_cancel()?;
        }
        let resolve_group = |expr: &SqlExpr| -> Option<Value> {
            if !matches!(expr, SqlExpr::Column(_)) {
                for (i, g) in effective_group_by.iter().enumerate() {
                    if group_expr_matches(expr, g) {
                        return Some(row[i].clone());
                    }
                }
            }
            if let SqlExpr::Func { name, args } = expr
                && (name == "STRING_AGG" || name == "STRING_AGG_DISTINCT")
                && let Some(pos) = aggs.iter().position(|s| s.matches_string_agg(name, args))
            {
                return Some(row[gb_len + pos].clone());
            }
            None
        };
        let resolve_col = |c: &ColRef| -> Result<Value> {
            if let Some(tbl) = &c.table
                && !known_quals.is_empty()
                && !known_quals.contains(&tbl.as_str())
            {
                return Err(Error::UnknownTableName { name: tbl.clone() });
            }
            if let Some(i) = resolve_grouped_col_idx(c, effective_group_by)? {
                return Ok(row[i].clone());
            }
            if c.table.is_none() {
                let matches: Vec<&SelectItem> = select
                    .items
                    .iter()
                    .filter(|it| match it {
                        SelectItem::Column { alias: Some(a), .. }
                        | SelectItem::Expr { alias: Some(a), .. } => *a == c.column,
                        _ => false,
                    })
                    .collect();
                if let [SelectItem::Expr { expr, .. }] = matches.as_slice()
                    && let Some(v) = resolve_group(expr)
                {
                    return Ok(v);
                }
            }
            Err(invalid(format!(
                "column {:?} must appear in GROUP BY",
                c.column
            )))
        };
        let resolve_agg = |func: AggFunc, arg: Option<&SqlExpr>| -> Result<Value> {
            let pos = aggs
                .iter()
                .position(|s| matches!(s, AggSpec::Std(f, a) if *f == func && a.as_ref() == arg))
                .ok_or_else(|| invalid(format!("aggregate {func:?} not found")))?;
            Ok(row[gb_len + pos].clone())
        };

        if let Some(h) = &select.having {
            let resolve_having_col = |c: &ColRef| -> Result<Value> {
                if let Ok(v) = resolve_col(c) {
                    return Ok(v);
                }
                if c.table.is_none() {
                    let matches: Vec<&SelectItem> = select
                        .items
                        .iter()
                        .filter(|it| match it {
                            SelectItem::Column { alias: Some(a), .. }
                            | SelectItem::Agg { alias: Some(a), .. }
                            | SelectItem::Expr { alias: Some(a), .. } => *a == c.column,
                            _ => false,
                        })
                        .collect();
                    if let [item] = matches.as_slice() {
                        return match item {
                            SelectItem::Column { col, .. } => resolve_col(col),
                            SelectItem::Agg { func, col, .. } => {
                                let arg = col.clone().map(SqlExpr::Column);
                                resolve_agg(*func, arg.as_ref())
                            }
                            SelectItem::Expr { expr, .. } => {
                                eval_sql_expr_with(expr, &resolve_col, &resolve_agg, &resolve_group)
                            }
                            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                                unreachable!()
                            }
                        };
                    }
                }
                Err(invalid(format!(
                    "HAVING column {:?} must appear in GROUP BY or be an aggregate alias",
                    c.column
                )))
            };
            if !expect_bool_condition(
                eval_sql_expr_with(h, &resolve_having_col, &resolve_agg, &resolve_group)?,
                "HAVING",
            )? {
                continue;
            }
        }

        let mut out_row = Vec::with_capacity(select.items.len());
        for item in &select.items {
            let val = match item {
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => unreachable!(),
                SelectItem::Column { col, .. } => resolve_col(col)?,
                SelectItem::Agg { func, col, .. } => {
                    let arg = col.clone().map(SqlExpr::Column);
                    resolve_agg(*func, arg.as_ref())?
                }
                SelectItem::Expr { expr, .. } => {
                    eval_sql_expr_with(expr, &resolve_col, &resolve_agg, &resolve_group)?
                }
            };
            out_row.push(val);
        }
        let order_key = if eval_order_keys {
            Some(eval_row_order_keys(
                &select.order_by,
                &out_row,
                &meta,
                &resolve_col,
                &resolve_agg,
                &resolve_group,
            )?)
        } else {
            None
        };
        if metered {
            pending_bytes += std::mem::size_of::<Vec<Value>>()
                + out_row
                    .iter()
                    .map(crate::budget::value_bytes)
                    .sum::<usize>();
            if let Some(ref key) = order_key {
                pending_bytes += std::mem::size_of::<Vec<Value>>()
                    + key.iter().map(crate::budget::value_bytes).sum::<usize>();
            }
            if pending_bytes >= 64 * 1024 {
                crate::budget::charge_checked(pending_bytes)?;
                pending_bytes = 0;
            }
        }
        if let Some(key) = order_key {
            sort_keys.push(key);
        }
        out_rows.push(out_row);
    }
    if metered && pending_bytes > 0 {
        crate::budget::charge_checked(pending_bytes)?;
    }

    validate_distinct_order_by(select, &meta)?;
    apply_post_ops_with_keys(
        &mut out_rows,
        eval_order_keys.then_some(sort_keys),
        &mut meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    rows_to_result_set(meta, out_rows)
}

fn collect_and_conjuncts<'a>(expr: &'a SqlExpr, out: &mut Vec<&'a SqlExpr>) {
    match expr {
        SqlExpr::And(a, b) => {
            collect_and_conjuncts(a, out);
            collect_and_conjuncts(b, out);
        }
        other => out.push(other),
    }
}

fn combine_sql_and(mut exprs: Vec<SqlExpr>) -> Option<SqlExpr> {
    let mut iter = exprs.drain(..);
    let first = iter.next()?;
    Some(iter.fold(first, |acc, e| SqlExpr::And(Box::new(acc), Box::new(e))))
}

/// Returns `true` if `expr` contains a cross-numeric comparison (`Int64` vs `Float64` / `Decimal`,
/// `Decimal` vs `Float64`, etc.) that cannot be losslessly coerced to a single column type for
/// index/zone-map pushdown (e.g. `int_col > 1.5`, `int_col = float_col`, `float_col = 2^53 + 1`).
fn infer_plain_operand_dt(
    expr: &SqlExpr,
    schema: &[(String, String, DataType)],
) -> Option<DataType> {
    match expr {
        SqlExpr::Column(c) => resolve_col_in_schema(c, schema).map(|idx| schema[idx].2),
        SqlExpr::Literal(v) => DataType::of_literal(v),
        SqlExpr::Agg { func, arg } => match func {
            AggFunc::Count | AggFunc::CountDistinct => Some(DataType::Int64),
            AggFunc::Avg | AggFunc::AvgDistinct => Some(DataType::Float64),
            AggFunc::Sum | AggFunc::SumDistinct | AggFunc::Min | AggFunc::Max => arg
                .as_deref()
                .and_then(|a| infer_plain_operand_dt(a, schema)),
        },
        _ => None,
    }
}

pub(crate) fn expr_has_non_coercible_mixed_cmp(
    expr: &SqlExpr,
    schema: &[(String, String, DataType)],
) -> bool {
    match expr {
        SqlExpr::Cmp(_, a, b) => {
            let mixed = match (a.as_ref(), b.as_ref()) {
                (other, SqlExpr::Literal(v)) | (SqlExpr::Literal(v), other) => {
                    if *v == Value::Null {
                        false
                    } else if let (Some(other_dt), Some(lit_dt)) = (
                        infer_plain_operand_dt(other, schema),
                        DataType::of_literal(v),
                    ) {
                        DataType::is_mixed_comparable(other_dt, lit_dt)
                            && v.try_coerce_cmp_literal(other_dt).is_none()
                    } else {
                        false
                    }
                }
                _ => match (
                    infer_plain_operand_dt(a, schema),
                    infer_plain_operand_dt(b, schema),
                ) {
                    (Some(t1), Some(t2)) => {
                        DataType::is_mixed_comparable(t1, t2) && !DataType::comparable(t1, t2)
                    }
                    _ => false,
                },
            };
            mixed
                || expr_has_non_coercible_mixed_cmp(a, schema)
                || expr_has_non_coercible_mixed_cmp(b, schema)
        }
        SqlExpr::And(a, b) | SqlExpr::Or(a, b) => {
            expr_has_non_coercible_mixed_cmp(a, schema)
                || expr_has_non_coercible_mixed_cmp(b, schema)
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) => {
            expr_has_non_coercible_mixed_cmp(a, schema)
        }
        SqlExpr::InSet { expr, values, .. } => {
            if let Some(lhs_dt) = infer_plain_operand_dt(expr, schema)
                && let Some(set_dt) = values.data_type()
                && DataType::is_mixed_comparable(lhs_dt, set_dt)
                && !DataType::comparable(lhs_dt, set_dt)
            {
                return true;
            }
            expr_has_non_coercible_mixed_cmp(expr, schema)
        }
        _ => false,
    }
}

/// Returns `true` if `select`'s `WHERE`, `HAVING`, or `JOIN ON` predicate contains a
/// cross-numeric comparison that must run via `expr_eval`'s `sql_cmp_mixed` instead of the
/// strict same-type `BoundExpr` planner.
pub(crate) fn select_has_non_coercible_mixed_cmp(
    reader: &impl Reader,
    select: &SelectStmt,
) -> bool {
    if select.filter.is_none()
        && select.having.is_none()
        && select.joins.iter().all(|j| j.on.is_none())
    {
        return false;
    }
    let Ok(schema) = build_scan_schema(reader, select) else {
        return false;
    };
    select
        .filter
        .as_ref()
        .is_some_and(|f| expr_has_non_coercible_mixed_cmp(f, &schema))
        || select
            .having
            .as_ref()
            .is_some_and(|h| expr_has_non_coercible_mixed_cmp(h, &schema))
        || select.joins.iter().any(|j| {
            j.on.as_ref()
                .is_some_and(|on| expr_has_non_coercible_mixed_cmp(on, &schema))
        })
}

/// Splits top-level `AND` conjuncts of `filter` into plain predicates (pushable into the base
/// planner/index scan) and row-expression predicates that stay in `post_filter`.
pub(super) fn split_pushable_filter(
    filter: Option<&SqlExpr>,
) -> (Option<SqlExpr>, Option<SqlExpr>) {
    split_pushable_filter_with_schema(filter, &[])
}

pub(super) fn split_pushable_filter_with_schema(
    filter: Option<&SqlExpr>,
    schema: &[(String, String, DataType)],
) -> (Option<SqlExpr>, Option<SqlExpr>) {
    let Some(f) = filter else {
        return (None, None);
    };
    let mut parts = Vec::new();
    collect_and_conjuncts(f, &mut parts);
    let mut plain = Vec::new();
    let mut post = Vec::new();
    for part in parts {
        if expr_needs_row_eval(part) || expr_has_non_coercible_mixed_cmp(part, schema) {
            post.push(part.clone());
        } else {
            plain.push(part.clone());
        }
    }
    (combine_sql_and(plain), combine_sql_and(post))
}

fn has_complex_outer_join(joins: &[JoinClause], schema: &[(String, String, DataType)]) -> bool {
    joins.iter().any(|jc| {
        jc.kind != crate::JoinKind::Inner
            && jc.on.as_ref().is_some_and(|on| {
                expr_needs_row_eval(on) || expr_has_non_coercible_mixed_cmp(on, schema)
            })
    })
}

fn exec_joins_with_expr_on(
    _reader: &impl Reader,
    select: &SelectStmt,
    exec_plain: &dyn Fn(&SelectStmt) -> Result<ResultSet>,
) -> Result<(ResultSet, Vec<String>)> {
    let Some(from) = &select.from else {
        return Err(invalid("JOIN requires a FROM clause"));
    };
    let metered = crate::budget::metered();
    type ScannedTable = (Vec<(String, DataType)>, Vec<String>, Vec<Vec<Value>>);
    let scan_table = |table: &super::parser::TableRef| -> Result<ScannedTable> {
        let stmt = SelectStmt {
            ctes: Vec::new(),
            distinct: false,
            items: vec![SelectItem::Wildcard],
            from: Some(table.clone()),
            joins: Vec::new(),
            filter: None,
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_expr: None,
            offset_expr: None,
            unions: Vec::new(),
        };
        let rs = exec_plain(&stmt)?;
        if metered {
            crate::budget::charge_checked(crate::budget::result_rows_bytes(&rs))?;
        }
        let cols = rs.columns().to_vec();
        let qual = table.alias.clone().unwrap_or_else(|| {
            table
                .name
                .rsplit_once('.')
                .map_or_else(|| table.name.clone(), |(_, tbl)| tbl.to_owned())
        });
        let quals = vec![qual; cols.len()];
        Ok((cols, quals, rs.to_rows()))
    };

    let no_agg = |_: AggFunc, _: Option<&SqlExpr>| -> Result<Value> {
        Err(invalid("aggregate functions are not allowed in JOIN ON"))
    };

    let (mut cur_cols, mut cur_quals, mut cur_rows) = scan_table(from)?;
    let mut join_guard = crate::budget::BudgetGuard::new();

    for jc in &select.joins {
        let (r_cols, r_quals, r_rows) = scan_table(&jc.table)?;
        let mut natural_pairs: Vec<(usize, usize)> = Vec::new();
        let mut r_keep: Vec<usize> = Vec::with_capacity(r_cols.len());
        if jc.natural {
            for (ri, (rname, _)) in r_cols.iter().enumerate() {
                if let Some(li) = cur_cols.iter().position(|(lname, _)| lname == rname) {
                    natural_pairs.push((li, ri));
                } else {
                    r_keep.push(ri);
                }
            }
        } else {
            r_keep.extend(0..r_cols.len());
        }

        let left_len = cur_cols.len();
        let mut eval_cols = Vec::with_capacity(left_len + r_cols.len());
        eval_cols.extend_from_slice(&cur_cols);
        eval_cols.extend_from_slice(&r_cols);
        let mut eval_quals = Vec::with_capacity(left_len + r_quals.len());
        eval_quals.extend_from_slice(&cur_quals);
        eval_quals.extend_from_slice(&r_quals);

        let mut next_rows: Vec<Vec<Value>> = Vec::new();
        let mut pending_bytes = 0usize;
        let charge_row = |row: &[Value],
                          pending: &mut usize,
                          guard: &mut crate::budget::BudgetGuard|
         -> Result<()> {
            if metered {
                *pending += std::mem::size_of::<Vec<Value>>()
                    + row.iter().map(crate::budget::value_bytes).sum::<usize>();
                if *pending >= 64 * 1024 {
                    guard.reserve(*pending)?;
                    *pending = 0;
                }
            }
            Ok(())
        };

        for l_row in &cur_rows {
            crate::budget::check_cancel()?;
            let mut matched = false;
            for (ri_idx, r_row) in r_rows.iter().enumerate() {
                if ri_idx & 0x3ff == 0 {
                    crate::budget::check_cancel()?;
                }
                let mut ok = true;
                for &(li, ri) in &natural_pairs {
                    if !matches!(safe_sql_cmp(&l_row[li], &r_row[ri])?, Some(Ordering::Equal)) {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    continue;
                }
                if let Some(on_expr) = jc.on.as_ref() {
                    let resolve_col = |c: &ColRef| -> Result<Value> {
                        let idx = resolve_col_in_meta(c, &eval_cols, &eval_quals)?;
                        if idx < left_len {
                            Ok(l_row[idx].clone())
                        } else {
                            Ok(r_row[idx - left_len].clone())
                        }
                    };
                    if !expect_bool_condition(
                        eval_sql_expr(on_expr, &resolve_col, &no_agg)?,
                        "JOIN ON",
                    )? {
                        continue;
                    }
                }
                match jc.kind {
                    crate::JoinKind::Inner | crate::JoinKind::Left => {
                        matched = true;
                        let mut combined = Vec::with_capacity(l_row.len() + r_keep.len());
                        combined.extend_from_slice(l_row);
                        for &ri in &r_keep {
                            combined.push(r_row[ri].clone());
                        }
                        charge_row(&combined, &mut pending_bytes, &mut join_guard)?;
                        next_rows.push(combined);
                    }
                    crate::JoinKind::Semi => {
                        matched = true;
                        charge_row(l_row, &mut pending_bytes, &mut join_guard)?;
                        next_rows.push(l_row.clone());
                        break;
                    }
                    crate::JoinKind::Anti => {
                        matched = true;
                        break;
                    }
                }
            }
            if !matched {
                match jc.kind {
                    crate::JoinKind::Left => {
                        let mut padded = Vec::with_capacity(l_row.len() + r_keep.len());
                        padded.extend_from_slice(l_row);
                        padded.resize(l_row.len() + r_keep.len(), Value::Null);
                        charge_row(&padded, &mut pending_bytes, &mut join_guard)?;
                        next_rows.push(padded);
                    }
                    crate::JoinKind::Anti => {
                        charge_row(l_row, &mut pending_bytes, &mut join_guard)?;
                        next_rows.push(l_row.clone());
                    }
                    crate::JoinKind::Inner | crate::JoinKind::Semi => {}
                }
            }
        }
        if metered && pending_bytes > 0 {
            join_guard.reserve(pending_bytes)?;
        }
        cur_rows = next_rows;
        if matches!(jc.kind, crate::JoinKind::Inner | crate::JoinKind::Left) {
            for &ri in &r_keep {
                cur_cols.push(r_cols[ri].clone());
                cur_quals.push(r_quals[ri].clone());
            }
        }
    }

    Ok((rows_to_result_set(cur_cols, cur_rows)?, cur_quals))
}

fn table_ref_qualifier(tr: &rizzdb_sql::TableRef) -> String {
    tr.alias.clone().unwrap_or_else(|| {
        tr.name
            .rsplit_once('.')
            .map_or_else(|| tr.name.clone(), |(_, tbl)| tbl.to_owned())
    })
}

fn qualify_expr_cols(expr: SqlExpr, scope: &[(String, String, DataType)]) -> SqlExpr {
    match expr {
        SqlExpr::Column(c) if c.table.is_none() => {
            if let Some(idx) = resolve_col_in_schema(&c, scope) {
                SqlExpr::Column(ColRef {
                    table: Some(scope[idx].0.clone()),
                    column: c.column,
                })
            } else {
                SqlExpr::Column(c)
            }
        }
        SqlExpr::Column(c) => SqlExpr::Column(c),
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => expr,
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
            op,
            Box::new(qualify_expr_cols(*a, scope)),
            Box::new(qualify_expr_cols(*b, scope)),
        ),
        SqlExpr::And(a, b) => SqlExpr::And(
            Box::new(qualify_expr_cols(*a, scope)),
            Box::new(qualify_expr_cols(*b, scope)),
        ),
        SqlExpr::Or(a, b) => SqlExpr::Or(
            Box::new(qualify_expr_cols(*a, scope)),
            Box::new(qualify_expr_cols(*b, scope)),
        ),
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            op,
            Box::new(qualify_expr_cols(*a, scope)),
            Box::new(qualify_expr_cols(*b, scope)),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(qualify_expr_cols(*a, scope))),
        SqlExpr::IsNull(a) => SqlExpr::IsNull(Box::new(qualify_expr_cols(*a, scope))),
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(qualify_expr_cols(*a, scope))),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(qualify_expr_cols(*expr, scope)),
            pattern: Box::new(qualify_expr_cols(*pattern, scope)),
            negated,
        },
        SqlExpr::Cast {
            expr,
            data_type,
            bound,
        } => SqlExpr::Cast {
            expr: Box::new(qualify_expr_cols(*expr, scope)),
            data_type,
            bound,
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(qualify_expr_cols(*expr, scope)),
            values,
            negated,
        },
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => SqlExpr::Case {
            operand: operand.map(|o| Box::new(qualify_expr_cols(*o, scope))),
            branches: branches
                .into_iter()
                .map(|(w, t)| (qualify_expr_cols(w, scope), qualify_expr_cols(t, scope)))
                .collect(),
            else_expr: else_expr.map(|e| Box::new(qualify_expr_cols(*e, scope))),
        },
        SqlExpr::Func { name, args } => SqlExpr::Func {
            name,
            args: args
                .into_iter()
                .map(|a| qualify_expr_cols(a, scope))
                .collect(),
        },
        SqlExpr::Agg { func, arg } => SqlExpr::Agg {
            func,
            arg: arg.map(|a| Box::new(qualify_expr_cols(*a, scope))),
        },
    }
}

fn split_complex_inner_join_on(
    from: Option<&rizzdb_sql::TableRef>,
    joins: &[JoinClause],
    schema: &[(String, String, DataType)],
) -> (Vec<JoinClause>, Option<SqlExpr>) {
    let mut out_joins = Vec::with_capacity(joins.len());
    let mut post_parts = Vec::new();
    let mut visible_quals: Vec<String> = Vec::with_capacity(joins.len() + 1);
    if let Some(tr) = from {
        visible_quals.push(table_ref_qualifier(tr));
    }
    for jc in joins {
        visible_quals.push(table_ref_qualifier(&jc.table));
        if jc.kind == crate::JoinKind::Inner
            && let Some(on_expr) = jc.on.as_ref()
        {
            let prefix_schema: Vec<(String, String, DataType)> = schema
                .iter()
                .filter(|(q, _, _)| visible_quals.iter().any(|vq| vq == q))
                .cloned()
                .collect();
            let (plain_on, post_on) =
                split_pushable_filter_with_schema(Some(on_expr), &prefix_schema);
            if let Some(p) = post_on {
                post_parts.push(qualify_expr_cols(p, &prefix_schema));
                out_joins.push(JoinClause {
                    kind: jc.kind,
                    table: jc.table.clone(),
                    on: plain_on,
                    natural: jc.natural,
                });
                continue;
            }
        }
        out_joins.push(jc.clone());
    }
    (out_joins, combine_sql_and(post_parts))
}

fn collect_expr_cols(expr: &SqlExpr, out: &mut Vec<ColRef>) {
    match expr {
        SqlExpr::Column(c) => out.push(c.clone()),
        SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::InSubquery { .. }
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => {}
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            collect_expr_cols(a, out);
            collect_expr_cols(b, out);
        }
        SqlExpr::Not(a) | SqlExpr::IsNull(a) | SqlExpr::Neg(a) | SqlExpr::InSet { expr: a, .. } => {
            collect_expr_cols(a, out)
        }
        SqlExpr::Like { expr, pattern, .. } => {
            collect_expr_cols(expr, out);
            collect_expr_cols(pattern, out);
        }
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_expr_cols(op, out);
            }
            for (w, t) in branches {
                collect_expr_cols(w, out);
                collect_expr_cols(t, out);
            }
            if let Some(el) = else_expr {
                collect_expr_cols(el, out);
            }
        }
        SqlExpr::Func { args, .. } => {
            for a in args {
                collect_expr_cols(a, out);
            }
        }
        SqlExpr::Cast { expr, .. } => collect_expr_cols(expr, out),
        SqlExpr::Agg { arg, .. } => {
            if let Some(a) = arg {
                collect_expr_cols(a, out);
            }
        }
    }
}

fn select_item_output_name(item: &SelectItem) -> Option<&str> {
    match item {
        SelectItem::Column { col, alias } => Some(alias.as_deref().unwrap_or(&col.column)),
        SelectItem::Expr { alias, .. } | SelectItem::Agg { alias, .. } => alias.as_deref(),
        SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => None,
    }
}

/// Collects base-table column references needed to evaluate `select.order_by` (excluding
/// unqualified names that resolve to an output alias in `select.items`).
fn collect_order_by_cols(select: &SelectStmt, out: &mut Vec<ColRef>) {
    for item in &select.order_by {
        match &item.target {
            OrderTarget::Expr(e) => collect_expr_cols(e, out),
            OrderTarget::Col(col) => {
                let matches_output = col.table.is_none()
                    && select.items.iter().any(|it| {
                        select_item_output_name(it).is_some_and(|name| name == col.column)
                    });
                if !matches_output {
                    out.push(col.clone());
                }
            }
            OrderTarget::Ordinal(_) | OrderTarget::Agg { .. } => {}
        }
    }
}

/// Returns `(qualifier, column_name, data_type)` for every live column exposed by `FROM` and
/// `INNER`/`LEFT` `JOIN`s in `SELECT *` order.
pub(super) fn build_scan_schema(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Result<Vec<(String, String, DataType)>> {
    let mut schema = Vec::new();
    let Some(from) = &select.from else {
        return Ok(schema);
    };
    let tid = reader.table_id(&from.name)?;
    let def = reader.table_def(tid)?;
    let q = from.alias.clone().unwrap_or_else(|| {
        from.name
            .rsplit_once('.')
            .map_or_else(|| from.name.clone(), |(_, tbl)| tbl.to_owned())
    });
    for (_, col) in def.live_columns() {
        schema.push((q.clone(), col.name.clone(), col.data_type));
    }
    for jc in &select.joins {
        if matches!(jc.kind, crate::JoinKind::Inner | crate::JoinKind::Left) {
            let rtid = reader.table_id(&jc.table.name)?;
            let rdef = reader.table_def(rtid)?;
            let rq = jc.table.alias.clone().unwrap_or_else(|| {
                jc.table
                    .name
                    .rsplit_once('.')
                    .map_or_else(|| jc.table.name.clone(), |(_, tbl)| tbl.to_owned())
            });
            for (_, col) in rdef.live_columns() {
                if jc.natural && schema.iter().any(|(_, name, _)| *name == col.name) {
                    continue;
                }
                schema.push((rq.clone(), col.name.clone(), col.data_type));
            }
        }
    }
    Ok(schema)
}

fn resolve_col_in_schema(c: &ColRef, schema: &[(String, String, DataType)]) -> Option<usize> {
    let mut found = None;
    for (i, (qual, name, _)) in schema.iter().enumerate() {
        if *name == c.column && c.table.as_ref().is_none_or(|t| qual == t) {
            if found.is_some() {
                return None;
            }
            found = Some(i);
        }
    }
    found
}

/// Builds a column-pruned `base_stmt.items` projection (falling back to `SelectItem::Wildcard`
/// when the query selects `*` or any column reference cannot be unambiguously resolved) along
/// with its aligned qualifier vector, optional kept schema indices, and full scan schema.
#[allow(clippy::type_complexity)]
fn build_pruned_base(
    reader: &impl Reader,
    select: &SelectStmt,
    post_filter: Option<&SqlExpr>,
    extra_cols: &[ColRef],
    include_select_items: bool,
) -> Result<(
    Vec<SelectItem>,
    Vec<String>,
    Option<Vec<usize>>,
    Vec<(String, String, DataType)>,
)> {
    let schema = build_scan_schema(reader, select)?;
    let all_quals = || schema.iter().map(|(q, _, _)| q.clone()).collect();
    if schema.is_empty()
        || select
            .items
            .iter()
            .any(|it| matches!(it, SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)))
    {
        return Ok((vec![SelectItem::Wildcard], all_quals(), None, schema));
    }

    let mut refs = Vec::new();
    if include_select_items {
        for item in &select.items {
            match item {
                SelectItem::Column { col, .. } => refs.push(col.clone()),
                SelectItem::Expr { expr, .. } => collect_expr_cols(expr, &mut refs),
                SelectItem::Agg { col: Some(c), .. } => refs.push(c.clone()),
                SelectItem::Agg { col: None, .. }
                | SelectItem::Wildcard
                | SelectItem::QualifiedWildcard(_) => {}
            }
        }
    }
    if let Some(pf) = post_filter {
        collect_expr_cols(pf, &mut refs);
    }
    refs.extend_from_slice(extra_cols);

    let mut kept = Vec::new();
    for c in &refs {
        let Some(idx) = resolve_col_in_schema(c, &schema) else {
            return Ok((vec![SelectItem::Wildcard], all_quals(), None, schema));
        };
        kept.push(idx);
    }
    kept.sort_unstable();
    kept.dedup();
    if kept.is_empty() {
        // Constant expressions (`SELECT 1 + 1 FROM t`) still need one column to preserve row count.
        kept.push(0);
    }

    let qualified = !select.joins.is_empty();
    let items: Vec<SelectItem> = kept
        .iter()
        .map(|&idx| SelectItem::Column {
            col: ColRef {
                table: qualified.then(|| schema[idx].0.clone()),
                column: schema[idx].1.clone(),
            },
            alias: None,
        })
        .collect();
    let quals: Vec<String> = kept.iter().map(|&idx| schema[idx].0.clone()).collect();
    Ok((items, quals, Some(kept), schema))
}

/// Maps `select.order_by` onto 1-based ordinals of `base_stmt.items` when `ORDER BY`, `LIMIT`,
/// and `OFFSET` can be pushed down cleanly into the base query (no residual `post_filter`, no
/// `DISTINCT`, and every sort key resolves unambiguously to an orderable base table column).
fn try_push_order_limit(
    select: &SelectStmt,
    post_filter: Option<&SqlExpr>,
    kept: Option<&[usize]>,
    schema: &[(String, String, DataType)],
) -> Option<Vec<OrderItem>> {
    if post_filter.is_some() || select.distinct {
        return None;
    }
    if select.order_by.is_empty() && select.limit.is_none() && select.offset.is_none() {
        return None;
    }
    let has_wildcard = select
        .items
        .iter()
        .any(|it| matches!(it, SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)));
    let base_pos_of = |schema_idx: usize| -> Option<usize> {
        match kept {
            Some(k) => k.iter().position(|&idx| idx == schema_idx),
            None => (schema_idx < schema.len()).then_some(schema_idx),
        }
    };

    let mut pushed = Vec::with_capacity(select.order_by.len());
    for item in &select.order_by {
        let schema_idx = match &item.target {
            OrderTarget::Expr(_) | OrderTarget::Agg { .. } => return None,
            OrderTarget::Ordinal(n) => {
                if has_wildcard {
                    return None;
                }
                match select.items.get(n.checked_sub(1)?)? {
                    SelectItem::Column { col, .. } => resolve_col_in_schema(col, schema)?,
                    _ => return None,
                }
            }
            OrderTarget::Col(col) => {
                if col.table.is_none() {
                    let matches: Vec<&SelectItem> = select
                        .items
                        .iter()
                        .filter(|it| {
                            select_item_output_name(it).is_some_and(|name| name == col.column)
                        })
                        .collect();
                    match matches.as_slice() {
                        [SelectItem::Column { col: base_col, .. }] => {
                            if has_wildcard {
                                // Wildcard may also emit a column with the same name (ambiguous).
                                return None;
                            }
                            resolve_col_in_schema(base_col, schema)?
                        }
                        [] => resolve_col_in_schema(col, schema)?,
                        // Computed expression alias or ambiguous output alias: evaluate post-scan.
                        _ => return None,
                    }
                } else {
                    resolve_col_in_schema(col, schema)?
                }
            }
        };
        if !schema[schema_idx].2.is_orderable() {
            return None;
        }
        let base_pos = base_pos_of(schema_idx)?;
        pushed.push(OrderItem {
            target: OrderTarget::Ordinal(base_pos + 1),
            order: item.order,
        });
    }
    Some(pushed)
}

pub(super) fn resolve_col_in_meta(
    c: &ColRef,
    cols: &[(String, DataType)],
    quals: &[String],
) -> Result<usize> {
    let mut found: Option<usize> = None;
    for (i, (name, _)) in cols.iter().enumerate() {
        if *name == c.column
            && match &c.table {
                Some(t) => quals.get(i).is_some_and(|q| q == t),
                None => true,
            }
        {
            if found.is_some() {
                return Err(invalid(format!("ambiguous column {:?}", c.column)));
            }
            found = Some(i);
        }
    }
    found.ok_or_else(|| Error::UnknownColumnName {
        name: c.column.clone(),
    })
}

pub(super) fn col_ref_matches(a: &ColRef, b: &ColRef) -> bool {
    if a.column != b.column {
        return false;
    }
    match (&a.table, &b.table) {
        (Some(ta), Some(tb)) => ta == tb,
        _ => true,
    }
}

pub(super) fn select_item_name(item: &SelectItem, idx: usize) -> String {
    match item {
        SelectItem::Wildcard => "*".to_owned(),
        SelectItem::QualifiedWildcard(q) => format!("{q}.*"),
        SelectItem::Column { col, alias } => alias.clone().unwrap_or_else(|| col.column.clone()),
        SelectItem::Agg { func, col, alias } => alias
            .clone()
            .unwrap_or_else(|| func.output_name(col.as_ref().map(|c| c.column.as_str()))),
        SelectItem::Expr { alias, .. } => alias.clone().unwrap_or_else(|| format!("expr_{idx}")),
    }
}

pub(super) fn infer_empty_meta(
    items: &[SelectItem],
    base_cols: &[(String, DataType)],
    quals: &[String],
) -> Result<Vec<(String, DataType)>> {
    let mut meta = Vec::new();
    let check_cap = |len: usize| -> Result<()> {
        if len >= rizzdb_sql::MAX_COLUMNS {
            return Err(invalid(format!(
                "SELECT projection exceeds maximum column limit ({})",
                rizzdb_sql::MAX_COLUMNS
            )));
        }
        Ok(())
    };
    for (i, item) in items.iter().enumerate() {
        match item {
            SelectItem::Wildcard => {
                if meta.len().saturating_add(base_cols.len()) > rizzdb_sql::MAX_COLUMNS {
                    return Err(invalid(format!(
                        "SELECT projection exceeds maximum column limit ({})",
                        rizzdb_sql::MAX_COLUMNS
                    )));
                }
                meta.extend(base_cols.iter().cloned());
            }
            SelectItem::QualifiedWildcard(qual) => {
                let mut found = false;
                for (ci, col) in base_cols.iter().enumerate() {
                    if quals.get(ci).is_some_and(|q| q == qual) {
                        found = true;
                        check_cap(meta.len())?;
                        meta.push(col.clone());
                    }
                }
                if !found {
                    return Err(Error::UnknownTableName { name: qual.clone() });
                }
            }
            SelectItem::Column { col, alias } => {
                check_cap(meta.len())?;
                let idx = resolve_col_in_meta(col, base_cols, quals)?;
                let name = alias.clone().unwrap_or_else(|| base_cols[idx].0.clone());
                meta.push((name, base_cols[idx].1));
            }
            SelectItem::Agg { func, col, .. } => {
                check_cap(meta.len())?;
                let input = col.as_ref().and_then(|c| {
                    resolve_col_in_meta(c, base_cols, quals)
                        .ok()
                        .map(|idx| base_cols[idx].1)
                });
                meta.push((
                    select_item_name(item, i),
                    super::describe::agg_output_type(*func, input),
                ));
            }
            SelectItem::Expr { expr, .. } => {
                check_cap(meta.len())?;
                let dt = super::describe::infer_expr_type_in_meta(expr, base_cols, quals)
                    .unwrap_or(DataType::Int64);
                meta.push((select_item_name(item, i), dt));
            }
        }
    }
    Ok(meta)
}

/// PostgreSQL rule (`SQLSTATE 42P10`): under `SELECT DISTINCT`, every `ORDER BY` expression must
/// appear in the `SELECT` list.
fn validate_distinct_order_by(select: &SelectStmt, meta: &[(String, DataType)]) -> Result<()> {
    if !select.distinct || select.order_by.is_empty() {
        return Ok(());
    }
    let col_in_select = |c: &ColRef| -> bool {
        select.items.iter().any(|it| match it {
            SelectItem::Wildcard => true,
            SelectItem::QualifiedWildcard(q) => {
                c.table.as_deref() == Some(q.as_str())
                    || (c.table.is_none() && meta.iter().any(|(n, _)| *n == c.column))
            }
            SelectItem::Column { col, alias } => {
                (c.table.is_none() && alias.as_deref().unwrap_or(&col.column) == c.column)
                    || col_ref_matches(c, col)
            }
            SelectItem::Agg { alias: Some(a), .. } => c.table.is_none() && *a == c.column,
            SelectItem::Expr { expr, alias } => {
                (c.table.is_none() && alias.as_deref() == Some(c.column.as_str()))
                    || matches!(expr, SqlExpr::Column(ec) if col_ref_matches(c, ec))
            }
            _ => false,
        })
    };
    for item in &select.order_by {
        let ok = match &item.target {
            OrderTarget::Ordinal(n) => *n >= 1 && *n <= meta.len(),
            OrderTarget::Col(c) => col_in_select(c),
            OrderTarget::Agg { func, col } => select.items.iter().any(|it| match it {
                SelectItem::Agg {
                    func: f, col: c, ..
                } => f == func && c == col,
                SelectItem::Expr {
                    expr: SqlExpr::Agg { func: f, arg },
                    ..
                } => {
                    f == func
                        && match (arg.as_deref(), col) {
                            (None, None) => true,
                            (Some(SqlExpr::Column(a)), Some(b)) => col_ref_matches(a, b),
                            _ => false,
                        }
                }
                _ => false,
            }),
            OrderTarget::Expr(e) => match e {
                SqlExpr::Literal(_) => true,
                SqlExpr::Column(c) => col_in_select(c),
                _ => select.items.iter().any(|it| match it {
                    SelectItem::Expr { expr, .. } => group_expr_matches(e, expr),
                    _ => false,
                }),
            },
        };
        if !ok {
            return Err(invalid(
                "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
            ));
        }
    }
    Ok(())
}

pub(super) fn eval_row_order_keys(
    order_by: &[OrderItem],
    out_row: &[Value],
    meta: &[(String, DataType)],
    resolve_col: &dyn Fn(&ColRef) -> Result<Value>,
    resolve_agg: &dyn Fn(AggFunc, Option<&SqlExpr>) -> Result<Value>,
    resolve_group: &dyn Fn(&SqlExpr) -> Option<Value>,
) -> Result<Vec<Value>> {
    let mut keys = Vec::with_capacity(order_by.len());
    for item in order_by {
        let v = match &item.target {
            OrderTarget::Col(col) => {
                if col.table.is_some() {
                    resolve_col(col)?
                } else {
                    let matches: Vec<usize> = meta
                        .iter()
                        .enumerate()
                        .filter(|(_, (name, _))| *name == col.column)
                        .map(|(i, _)| i)
                        .collect();
                    match matches.as_slice() {
                        [one] => out_row[*one].clone(),
                        [] => resolve_col(col)?,
                        _ => {
                            return Err(invalid(format!(
                                "ambiguous ORDER BY column {:?}",
                                col.column
                            )));
                        }
                    }
                }
            }
            OrderTarget::Ordinal(n) => {
                if *n == 0 || *n > out_row.len() {
                    return Err(invalid(format!(
                        "ORDER BY position {n} is not in select list"
                    )));
                }
                out_row[*n - 1].clone()
            }
            OrderTarget::Agg { func, col } => {
                let arg = col.clone().map(SqlExpr::Column);
                resolve_agg(*func, arg.as_ref())?
            }
            OrderTarget::Expr(expr) => {
                eval_sql_expr_with(expr, resolve_col, resolve_agg, resolve_group)?
            }
        };
        if matches!(v, Value::Json(_)) {
            return Err(invalid("ORDER BY on Json"));
        }
        keys.push(v);
    }
    Ok(keys)
}

pub(super) fn cmp_order_val(a: &Value, b: &Value, order: Order) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => {
            if order.nulls_first() {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, Value::Null) => {
            if order.nulls_first() {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (x, y) if x.kind().is_some() && x.kind() == y.kind() => {
            let ord = x.sql_cmp(y).unwrap_or(Ordering::Equal);
            if order.is_desc() { ord.reverse() } else { ord }
        }
        _ => Ordering::Equal,
    }
}

/// Reconciles per-column value types across all output rows (`ADR-0026`):
/// - Mixed-scale `Decimal` values in the same column are losslessly widened via
///   [`DataType::common_type`] + [`Value::coerce_to_type`] (or rejected if rescaling overflows 18
///   digits).
/// - Incompatible types in the same column return `InvalidQuery` instead of panicking or silently
///   reinterpreting physical storage in `Column::push`.
pub(super) fn reconcile_result_columns(
    meta: &mut [(String, DataType)],
    rows: &mut [Vec<Value>],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    for (ci, (col_name, col_dt)) in meta.iter_mut().enumerate() {
        let mut common: Option<DataType> = None;
        for row in rows.iter() {
            if let Some(dt) = value_data_type(&row[ci]) {
                common = Some(match common {
                    None => dt,
                    Some(prev) => prev.common_type(dt).ok_or_else(|| {
                        invalid(format!(
                            "incompatible types {prev:?} and {dt:?} in column {col_name:?}"
                        ))
                    })?,
                });
            }
        }
        let Some(target) = common else {
            continue;
        };
        // Preserve a table column's exact declared `DataType` (e.g. `Decimal(10, 2)`) when it
        // already admits every non-NULL value in the column; otherwise adopt the reconciled type.
        let keep_declared = rows
            .iter()
            .all(|r| r[ci] == Value::Null || col_dt.admits(&r[ci]));
        if !keep_declared {
            let can_coerce_to_declared = col_dt.decimal_scale_ge(target)
                && rows
                    .iter()
                    .all(|r| r[ci] == Value::Null || r[ci].clone().coerce_to_type(*col_dt).is_ok());
            if can_coerce_to_declared {
                for row in rows.iter_mut() {
                    if row[ci] != Value::Null && !col_dt.admits(&row[ci]) {
                        let val = std::mem::replace(&mut row[ci], Value::Null);
                        row[ci] = val.coerce_to_type(*col_dt)?;
                    }
                }
            } else {
                let target = col_dt.common_type(target).unwrap_or(target);
                *col_dt = target;
                for row in rows.iter_mut() {
                    if row[ci] != Value::Null && !target.admits(&row[ci]) {
                        let val = std::mem::replace(&mut row[ci], Value::Null);
                        row[ci] = val.coerce_to_type(target)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Reconciles pre-evaluated `ORDER BY` sort keys so mixed-scale `Decimal`s compare at a common
/// scale and incompatible types fail with `InvalidQuery` instead of panicking in `sql_cmp`.
pub(super) fn reconcile_sort_keys(keys: &mut [Vec<Value>], key_count: usize) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    for ki in 0..key_count {
        let mut common: Option<DataType> = None;
        for row_keys in keys.iter() {
            if let Some(dt) = value_data_type(&row_keys[ki]) {
                common = Some(match common {
                    None => dt,
                    Some(prev) => prev.common_type(dt).ok_or_else(|| {
                        invalid(format!(
                            "incompatible types {prev:?} and {dt:?} in ORDER BY key {}",
                            ki + 1
                        ))
                    })?,
                });
            }
        }
        let Some(target) = common else {
            continue;
        };
        for row_keys in keys.iter_mut() {
            if row_keys[ki] != Value::Null && !target.admits(&row_keys[ki]) {
                let val = std::mem::replace(&mut row_keys[ki], Value::Null);
                row_keys[ki] = val.coerce_to_type(target)?;
            }
        }
    }
    Ok(())
}

pub(super) fn apply_post_ops_with_keys(
    rows: &mut Vec<Vec<Value>>,
    mut sort_keys: Option<Vec<Vec<Value>>>,
    meta: &mut [(String, DataType)],
    order_by: &[OrderItem],
    distinct: bool,
    offset: usize,
    limit: Option<usize>,
) -> Result<()> {
    reconcile_result_columns(meta, rows)?;
    if !order_by.is_empty() {
        if let Some(ref mut keys) = sort_keys {
            reconcile_sort_keys(keys, order_by.len())?;
            let mut idx: Vec<usize> = (0..rows.len()).collect();
            idx.sort_by(|&ai, &bi| {
                for (ki, item) in order_by.iter().enumerate() {
                    let ord = cmp_order_val(&keys[ai][ki], &keys[bi][ki], item.order);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
            let old = std::mem::take(rows);
            let mut slots: Vec<Option<Vec<Value>>> = old.into_iter().map(Some).collect();
            rows.reserve(idx.len());
            for i in idx {
                rows.push(slots[i].take().expect("unique index"));
            }
        } else {
            let mut keys: Vec<(usize, Order)> = Vec::with_capacity(order_by.len());
            for item in order_by {
                let pos = match &item.target {
                    OrderTarget::Col(col) => {
                        let matches: Vec<usize> = meta
                            .iter()
                            .enumerate()
                            .filter(|(_, (name, _))| *name == col.column)
                            .map(|(i, _)| i)
                            .collect();
                        match matches.as_slice() {
                            [one] => *one,
                            [] => {
                                return Err(Error::UnknownColumnName {
                                    name: col.column.clone(),
                                });
                            }
                            _ => {
                                return Err(invalid(format!(
                                    "ambiguous ORDER BY column {:?}",
                                    col.column
                                )));
                            }
                        }
                    }
                    OrderTarget::Ordinal(n) => {
                        if *n == 0 || *n > meta.len() {
                            return Err(invalid(format!(
                                "ORDER BY position {n} is not in select list"
                            )));
                        }
                        *n - 1
                    }
                    OrderTarget::Agg { .. } | OrderTarget::Expr(_) => {
                        unreachable!("pre-evaluated in sort_keys")
                    }
                };
                if !meta[pos].1.is_orderable() {
                    return Err(invalid("ORDER BY on Json"));
                }
                keys.push((pos, item.order));
            }
            rows.sort_by(|a, b| {
                for &(pos, order) in &keys {
                    let ord = cmp_order_val(&a[pos], &b[pos], order);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
        }
    }
    if distinct {
        let mut seen: HashSet<
            Vec<SqlSetValue>,
            std::hash::BuildHasherDefault<crate::kernels::FxHasher>,
        > = HashSet::with_capacity_and_hasher(rows.len(), Default::default());
        let mut unique: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
        let mut guard = crate::budget::BudgetGuard::new();
        let metered = crate::budget::metered();
        let mut pending_bytes = 0usize;
        for (i, row) in rows.drain(..).enumerate() {
            if i & 0x3ff == 0 {
                crate::budget::check_cancel()?;
            }
            let key: Vec<SqlSetValue> = row.iter().cloned().map(SqlSetValue).collect();
            if seen.insert(key) {
                if metered {
                    pending_bytes += std::mem::size_of::<Vec<Value>>()
                        + row.iter().map(crate::budget::value_bytes).sum::<usize>();
                    if pending_bytes >= 64 * 1024 {
                        guard.reserve(pending_bytes)?;
                        pending_bytes = 0;
                    }
                }
                unique.push(row);
            }
        }
        if metered && pending_bytes > 0 {
            guard.reserve(pending_bytes)?;
        }
        *rows = unique;
    }
    if offset >= rows.len() {
        rows.clear();
        return Ok(());
    }
    if offset > 0 {
        rows.drain(..offset);
    }
    if let Some(lim) = limit
        && rows.len() > lim
    {
        rows.truncate(lim);
    }
    Ok(())
}

pub(super) fn rows_to_result_set(
    mut meta: Vec<(String, DataType)>,
    mut rows: Vec<Vec<Value>>,
) -> Result<ResultSet> {
    if rows.is_empty() {
        return Ok(ResultSet::new(meta, Vec::new()));
    }
    reconcile_result_columns(&mut meta, &mut rows)?;
    let mut cols: Vec<Column> = meta.iter().map(|(_, dt)| Column::empty(*dt)).collect();
    for row in &rows {
        for (col, val) in cols.iter_mut().zip(row.iter()) {
            col.push(val);
        }
    }
    Ok(ResultSet::new(meta, vec![ResultBatch::new(cols)]))
}

fn expr_has_branch_coercion_candidate(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Case { .. } => true,
        SqlExpr::Func { name, args } => {
            matches!(name.as_str(), "COALESCE" | "GREATEST" | "LEAST")
                || args.iter().any(expr_has_branch_coercion_candidate)
        }
        SqlExpr::Cmp(_, a, b)
        | SqlExpr::And(a, b)
        | SqlExpr::Or(a, b)
        | SqlExpr::BinOp(_, a, b) => {
            expr_has_branch_coercion_candidate(a) || expr_has_branch_coercion_candidate(b)
        }
        SqlExpr::Not(a)
        | SqlExpr::IsNull(a)
        | SqlExpr::Neg(a)
        | SqlExpr::Cast { expr: a, .. }
        | SqlExpr::InSet { expr: a, .. } => expr_has_branch_coercion_candidate(a),
        SqlExpr::Like { expr, pattern, .. } => {
            expr_has_branch_coercion_candidate(expr) || expr_has_branch_coercion_candidate(pattern)
        }
        SqlExpr::Agg { arg, .. } => arg
            .as_deref()
            .is_some_and(expr_has_branch_coercion_candidate),
        SqlExpr::InSubquery { expr, .. } => expr_has_branch_coercion_candidate(expr),
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => false,
    }
}

fn select_has_branch_coercion_candidate(select: &SelectStmt) -> bool {
    select.items.iter().any(|it| match it {
        SelectItem::Expr { expr, .. } => expr_has_branch_coercion_candidate(expr),
        _ => false,
    }) || select.joins.iter().any(|j| {
        j.on.as_ref()
            .is_some_and(expr_has_branch_coercion_candidate)
    }) || select
        .filter
        .as_ref()
        .is_some_and(expr_has_branch_coercion_candidate)
        || select
            .group_by
            .iter()
            .any(expr_has_branch_coercion_candidate)
        || select
            .having
            .as_ref()
            .is_some_and(expr_has_branch_coercion_candidate)
        || select.order_by.iter().any(|o| match &o.target {
            OrderTarget::Expr(e) => expr_has_branch_coercion_candidate(e),
            _ => false,
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InferredDt {
    Known(DataType),
    Null,
    Unknown,
}

fn fold_inferred_common_dt(iter: impl IntoIterator<Item = InferredDt>) -> InferredDt {
    let mut acc: Option<DataType> = None;
    for item in iter {
        match item {
            InferredDt::Null => {}
            InferredDt::Unknown => return InferredDt::Unknown,
            InferredDt::Known(dt) => match acc {
                None => acc = Some(dt),
                Some(prev) => match prev.common_type(dt) {
                    Some(c) => acc = Some(c),
                    None => return InferredDt::Unknown,
                },
            },
        }
    }
    acc.map_or(InferredDt::Null, InferredDt::Known)
}

fn infer_scan_expr_dt(
    expr: &SqlExpr,
    col_dt: &impl Fn(&ColRef) -> Option<DataType>,
    subq_dt: &impl Fn(&SelectStmt) -> Option<DataType>,
) -> InferredDt {
    match expr {
        SqlExpr::Column(c) => col_dt(c).map_or(InferredDt::Unknown, InferredDt::Known),
        SqlExpr::Literal(Value::Null) => InferredDt::Null,
        SqlExpr::Literal(v) => value_data_type(v).map_or(InferredDt::Unknown, InferredDt::Known),
        SqlExpr::Cast { data_type, .. } => InferredDt::Known(*data_type),
        SqlExpr::Neg(a) => infer_scan_expr_dt(a, col_dt, subq_dt),
        SqlExpr::BinOp(_, a, b) => fold_inferred_common_dt([
            infer_scan_expr_dt(a, col_dt, subq_dt),
            infer_scan_expr_dt(b, col_dt, subq_dt),
        ]),
        SqlExpr::Case {
            branches,
            else_expr,
            ..
        } => fold_inferred_common_dt(
            branches
                .iter()
                .map(|(_, t)| infer_scan_expr_dt(t, col_dt, subq_dt))
                .chain(
                    else_expr
                        .as_deref()
                        .map(|e| infer_scan_expr_dt(e, col_dt, subq_dt)),
                ),
        ),
        SqlExpr::Func { name, args } => match name.as_str() {
            "NULLIF" => args.first().map_or(InferredDt::Unknown, |a| {
                infer_scan_expr_dt(a, col_dt, subq_dt)
            }),
            "COALESCE" | "GREATEST" | "LEAST" | "ABS" | "ROUND" | "FLOOR" | "CEIL" => {
                fold_inferred_common_dt(args.iter().map(|a| infer_scan_expr_dt(a, col_dt, subq_dt)))
            }
            "PG_CAST_NUMERIC" => {
                DataType::decimal(38, 0).map_or(InferredDt::Unknown, InferredDt::Known)
            }
            "JSON_FLOAT" | "BM25" | "SQRT" | "POWER" | "POW" | "EXP" | "LN" => {
                InferredDt::Known(DataType::Float64)
            }
            "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" | "OCTET_LENGTH" | "POSITION"
            | "STRPOS" | "JSON_INT" => InferredDt::Known(DataType::Int64),
            "UPPER" | "LOWER" | "TRIM" | "BTRIM" | "LTRIM" | "RTRIM" | "SUBSTR" | "SUBSTRING"
            | "CONCAT" | "CONCAT_WS" | "CONCAT_OP" | "REPLACE" | "LEFT" | "RIGHT" | "LPAD"
            | "RPAD" | "REVERSE" | "REPEAT" | "JSON_TEXT" | "JSON_FIELD_TEXT" => {
                InferredDt::Known(DataType::Text)
            }
            "JSON_EXTRACT" | "JSON_FIELD" => InferredDt::Known(DataType::Json),
            "JSON_BOOL" => InferredDt::Known(DataType::Bool),
            _ => InferredDt::Unknown,
        },
        SqlExpr::Cmp(..)
        | SqlExpr::And(..)
        | SqlExpr::Or(..)
        | SqlExpr::Not(_)
        | SqlExpr::IsNull(_)
        | SqlExpr::Like { .. }
        | SqlExpr::InSubquery { .. }
        | SqlExpr::InSet { .. }
        | SqlExpr::Exists { .. } => InferredDt::Known(DataType::Bool),
        SqlExpr::Agg { func, arg } => match func {
            AggFunc::Count | AggFunc::CountDistinct => InferredDt::Known(DataType::Int64),
            AggFunc::Avg | AggFunc::AvgDistinct => {
                match arg.as_deref().map_or(InferredDt::Unknown, |a| {
                    infer_scan_expr_dt(a, col_dt, subq_dt)
                }) {
                    InferredDt::Known(dt) => {
                        InferredDt::Known(dt.avg_type().unwrap_or(DataType::Float64))
                    }
                    InferredDt::Null => InferredDt::Known(DataType::Float64),
                    InferredDt::Unknown => InferredDt::Unknown,
                }
            }
            AggFunc::Sum | AggFunc::SumDistinct | AggFunc::Min | AggFunc::Max => {
                arg.as_deref().map_or(InferredDt::Unknown, |a| {
                    infer_scan_expr_dt(a, col_dt, subq_dt)
                })
            }
        },
        SqlExpr::ScalarSubquery(sub) => subq_dt(sub).map_or(InferredDt::Unknown, InferredDt::Known),
        SqlExpr::ArraySubquery(_) => InferredDt::Known(DataType::Text),
        SqlExpr::Param(_) => InferredDt::Unknown,
    }
}

/// Statically infers the SQL [`DataType`] of `expr` using column and scalar-subquery resolvers.
pub(super) fn infer_expr_static_dt(
    expr: &SqlExpr,
    col_dt: &impl Fn(&ColRef) -> Option<DataType>,
    subq_dt: &impl Fn(&SelectStmt) -> Option<DataType>,
) -> Option<DataType> {
    match infer_scan_expr_dt(expr, col_dt, subq_dt) {
        InferredDt::Known(dt) => Some(dt),
        InferredDt::Null | InferredDt::Unknown => None,
    }
}

fn wrap_branch_common_dt(node: SqlExpr, branch_dts: &[InferredDt], changed: &mut bool) -> SqlExpr {
    let InferredDt::Known(common_dt) = fold_inferred_common_dt(branch_dts.iter().copied()) else {
        return node;
    };
    if common_dt.is_decimal() {
        if branch_dts
            .iter()
            .any(|dt| matches!(dt, InferredDt::Known(t) if !t.is_decimal()))
        {
            *changed = true;
            if DataType::decimal(38, 19).is_ok_and(|cap| cap.decimal_scale_ge(common_dt)) {
                return SqlExpr::Cast {
                    expr: Box::new(node),
                    data_type: common_dt,
                    bound: None,
                };
            }
            return SqlExpr::Func {
                name: "PG_CAST_NUMERIC".to_owned(),
                args: vec![node],
            };
        }
        return node;
    }
    if branch_dts
        .iter()
        .any(|dt| matches!(dt, InferredDt::Known(t) if *t != common_dt))
    {
        *changed = true;
        return SqlExpr::Cast {
            expr: Box::new(node),
            data_type: common_dt,
            bound: None,
        };
    }
    node
}

fn unify_float_branches_in_expr(
    expr: &SqlExpr,
    col_dt: &impl Fn(&ColRef) -> Option<DataType>,
    changed: &mut bool,
) -> SqlExpr {
    let no_subq = |_: &SelectStmt| None;
    match expr {
        SqlExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            let new_op = operand
                .as_deref()
                .map(|e| Box::new(unify_float_branches_in_expr(e, col_dt, changed)));
            let new_branches: Vec<(SqlExpr, SqlExpr)> = branches
                .iter()
                .map(|(w, t)| {
                    (
                        unify_float_branches_in_expr(w, col_dt, changed),
                        unify_float_branches_in_expr(t, col_dt, changed),
                    )
                })
                .collect();
            let new_else = else_expr
                .as_deref()
                .map(|e| Box::new(unify_float_branches_in_expr(e, col_dt, changed)));
            let branch_dts: Vec<InferredDt> = new_branches
                .iter()
                .map(|(_, t)| infer_scan_expr_dt(t, col_dt, &no_subq))
                .chain(
                    new_else
                        .as_deref()
                        .map(|e| infer_scan_expr_dt(e, col_dt, &no_subq)),
                )
                .collect();
            let node = SqlExpr::Case {
                operand: new_op,
                branches: new_branches,
                else_expr: new_else,
            };
            wrap_branch_common_dt(node, &branch_dts, changed)
        }
        SqlExpr::Func { name, args } => {
            let new_args: Vec<SqlExpr> = args
                .iter()
                .map(|a| unify_float_branches_in_expr(a, col_dt, changed))
                .collect();
            let branch_dts: Vec<InferredDt> =
                if matches!(name.as_str(), "COALESCE" | "GREATEST" | "LEAST") {
                    new_args
                        .iter()
                        .map(|a| infer_scan_expr_dt(a, col_dt, &no_subq))
                        .collect()
                } else {
                    Vec::new()
                };
            let node = SqlExpr::Func {
                name: name.clone(),
                args: new_args,
            };
            if branch_dts.is_empty() {
                node
            } else {
                wrap_branch_common_dt(node, &branch_dts, changed)
            }
        }
        SqlExpr::Cmp(op, a, b) => SqlExpr::Cmp(
            *op,
            Box::new(unify_float_branches_in_expr(a, col_dt, changed)),
            Box::new(unify_float_branches_in_expr(b, col_dt, changed)),
        ),
        SqlExpr::And(a, b) => SqlExpr::And(
            Box::new(unify_float_branches_in_expr(a, col_dt, changed)),
            Box::new(unify_float_branches_in_expr(b, col_dt, changed)),
        ),
        SqlExpr::Or(a, b) => SqlExpr::Or(
            Box::new(unify_float_branches_in_expr(a, col_dt, changed)),
            Box::new(unify_float_branches_in_expr(b, col_dt, changed)),
        ),
        SqlExpr::BinOp(op, a, b) => SqlExpr::BinOp(
            *op,
            Box::new(unify_float_branches_in_expr(a, col_dt, changed)),
            Box::new(unify_float_branches_in_expr(b, col_dt, changed)),
        ),
        SqlExpr::Not(a) => SqlExpr::Not(Box::new(unify_float_branches_in_expr(a, col_dt, changed))),
        SqlExpr::IsNull(a) => {
            SqlExpr::IsNull(Box::new(unify_float_branches_in_expr(a, col_dt, changed)))
        }
        SqlExpr::Neg(a) => SqlExpr::Neg(Box::new(unify_float_branches_in_expr(a, col_dt, changed))),
        SqlExpr::Like {
            expr,
            pattern,
            negated,
        } => SqlExpr::Like {
            expr: Box::new(unify_float_branches_in_expr(expr, col_dt, changed)),
            pattern: Box::new(unify_float_branches_in_expr(pattern, col_dt, changed)),
            negated: *negated,
        },
        SqlExpr::Cast {
            expr,
            data_type,
            bound,
        } => SqlExpr::Cast {
            expr: Box::new(unify_float_branches_in_expr(expr, col_dt, changed)),
            data_type: *data_type,
            bound: *bound,
        },
        SqlExpr::InSet {
            expr,
            values,
            negated,
        } => SqlExpr::InSet {
            expr: Box::new(unify_float_branches_in_expr(expr, col_dt, changed)),
            values: std::sync::Arc::clone(values),
            negated: *negated,
        },
        SqlExpr::Agg { func, arg } => SqlExpr::Agg {
            func: *func,
            arg: arg
                .as_deref()
                .map(|a| Box::new(unify_float_branches_in_expr(a, col_dt, changed))),
        },
        SqlExpr::InSubquery {
            expr,
            subquery,
            negated,
        } => SqlExpr::InSubquery {
            expr: Box::new(unify_float_branches_in_expr(expr, col_dt, changed)),
            subquery: subquery.clone(),
            negated: *negated,
        },
        SqlExpr::Column(_)
        | SqlExpr::Literal(_)
        | SqlExpr::Param(_)
        | SqlExpr::Exists { .. }
        | SqlExpr::ScalarSubquery(_)
        | SqlExpr::ArraySubquery(_) => expr.clone(),
    }
}

/// Resolves mixed-type `CASE`/`COALESCE`/`GREATEST`/`LEAST` expressions (`Int64`+`Decimal`,
/// `Int64`/`Decimal`+`Float64`, `Date`+`Timestamp`) by wrapping them in an explicit coercion up
/// front, so arithmetic (`/`), `JOIN ON`, `GROUP BY`, `SELECT DISTINCT`, and
/// `COUNT/SUM/AVG(DISTINCT)` operate on the unified SQL expression type.
pub(super) fn unify_float_branch_exprs(
    reader: &impl Reader,
    select: &SelectStmt,
) -> Option<SelectStmt> {
    if !select_has_branch_coercion_candidate(select) {
        return None;
    }
    let schema = if select.from.is_some() {
        build_scan_schema(reader, select).unwrap_or_default()
    } else {
        Vec::new()
    };
    let quals: Vec<String> = schema.iter().map(|(q, _, _)| q.clone()).collect();
    let meta: Vec<(String, DataType)> = schema.into_iter().map(|(_, n, dt)| (n, dt)).collect();
    let col_dt = |c: &ColRef| -> Option<DataType> {
        resolve_col_in_meta(c, &meta, &quals)
            .ok()
            .map(|idx| meta[idx].1)
    };

    let mut changed = false;
    let items: Vec<SelectItem> = select
        .items
        .iter()
        .map(|it| match it {
            SelectItem::Expr { expr, alias } => SelectItem::Expr {
                expr: unify_float_branches_in_expr(expr, &col_dt, &mut changed),
                alias: alias.clone(),
            },
            other => other.clone(),
        })
        .collect();
    let joins = select
        .joins
        .iter()
        .map(|j| {
            let mut nj = j.clone();
            nj.on =
                j.on.as_ref()
                    .map(|on| unify_float_branches_in_expr(on, &col_dt, &mut changed));
            nj
        })
        .collect();
    let filter = select
        .filter
        .as_ref()
        .map(|f| unify_float_branches_in_expr(f, &col_dt, &mut changed));
    let group_by: Vec<SqlExpr> = select
        .group_by
        .iter()
        .map(|g| unify_float_branches_in_expr(g, &col_dt, &mut changed))
        .collect();
    let having = select
        .having
        .as_ref()
        .map(|h| unify_float_branches_in_expr(h, &col_dt, &mut changed));
    let order_by: Vec<OrderItem> = select
        .order_by
        .iter()
        .map(|o| OrderItem {
            target: match &o.target {
                OrderTarget::Expr(e) => {
                    OrderTarget::Expr(unify_float_branches_in_expr(e, &col_dt, &mut changed))
                }
                other => other.clone(),
            },
            order: o.order,
        })
        .collect();

    if !changed {
        return None;
    }
    let mut out = select.clone();
    out.items = items;
    out.joins = joins;
    out.filter = filter;
    out.group_by = group_by;
    out.having = having;
    out.order_by = order_by;
    Some(out)
}
