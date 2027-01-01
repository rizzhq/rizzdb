//! Single generic scalar expression tree evaluator shared by `rizzdb-funcs::index_eval` and
//! `rizzdb-exec::expr` (`docs/internals/indexes-and-segments.md`, `ADR-0079`, `ADR-0080`).
//!
//! All shared scalar algebra (`Cast`, `Neg`, iterative left-spine `BinOp`, `Cmp`, 3VL `And`/`Or`,
//! `Not`, `IsNull`, `Like`, `InList`, `Case`, iterative `CONCAT_OP`, lazy `COALESCE`, statically
//! typed `PG_ARRAY`, `PG_ARRAY_INDEX`, `ARRAY_POSITION`, and `eval_scalar`) runs through this
//! single kernel so expression indexes and SQL query evaluation cannot diverge.

use std::cmp::Ordering;

use rizzdb_core::ast::CmpOp;
use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{
    ArrayElemType, CastContext, CastRegistry, CastTarget, DataType, DepthBudget, Error, NumericOp,
    QueryErrorKind, Result, Value,
};

use crate::{
    MAX_SCALAR_STRING_BYTES, build_multidim_array, build_pg_array_values, eval_array_position,
    eval_array_subscript_text, eval_scalar, infer_array_elem_type, invalid, value_data_type,
};

/// One scalar expression node exposed to [`eval_scalar_tree`].
pub enum ScalarNode<'a, E> {
    /// Already-evaluated leaf or engine-specific expression value (`Column`, `Literal`, `Param`,
    /// `InSet`, `InitPlan`, `RowCompare`, etc.).
    Value(Value),
    /// Explicit or implicit SQL `CAST(expr AS target)`.
    Cast {
        /// Inner expression to evaluate before casting.
        expr: &'a E,
        /// Target cast type and optional length bound.
        target: &'a CastTarget,
        /// `true` when `expr` is statically `DataType::Timestamptz` and `target` is scalar `Text`
        /// so `format_pg_tz_str_in` runs before applying any `VARCHAR`/`CHAR` length bound.
        is_tz_to_text: bool,
    },
    /// Unary numeric negation (`-expr`).
    Neg(&'a E),
    /// Binary arithmetic (`+`, `-`, `*`, `/`, `%`); left-deep spines fold iteratively.
    BinOp {
        /// Core arithmetic operator.
        op: NumericOp,
        /// Left operand.
        lhs: &'a E,
        /// Right operand.
        rhs: &'a E,
        /// Optional resolved result type (preserves exact decimal division scale).
        result_type: Option<DataType>,
    },
    /// Binary comparison (`=`, `<>`, `<`, `<=`, `>`, `>=`).
    Cmp {
        /// Comparison operator.
        op: CmpOp,
        /// Left operand.
        lhs: &'a E,
        /// Right operand.
        rhs: &'a E,
    },
    /// 3VL conjunction (`AND`) with left-to-right short-circuit.
    And(&'a E, &'a E),
    /// 3VL disjunction (`OR`) with left-to-right short-circuit.
    Or(&'a E, &'a E),
    /// 3VL logical negation (`NOT`).
    Not(&'a E),
    /// `expr IS NULL`.
    IsNull(&'a E),
    /// `expr [NOT] LIKE pattern`.
    Like {
        /// Subject expression.
        expr: &'a E,
        /// Pattern expression.
        pattern: &'a E,
        /// `true` for `NOT LIKE`.
        negated: bool,
    },
    /// `expr [NOT] IN (v1, v2, ...)` over constant values.
    InList {
        /// Subject expression.
        expr: &'a E,
        /// Constant list items.
        values: &'a [Value],
        /// `true` for `NOT IN`.
        negated: bool,
    },
    /// Searched or simple `CASE ... WHEN ... THEN ... [ELSE ...] END`.
    Case {
        /// Simple `CASE operand` expression, or `None` for searched `CASE`.
        operand: Option<&'a E>,
        /// `(when, then)` pairs.
        branches: &'a [(E, E)],
        /// Optional `ELSE` expression.
        else_expr: Option<&'a E>,
    },
    /// Scalar function or lowered operator call.
    Func {
        /// Uppercase canonical function name.
        name: &'a str,
        /// Argument expressions.
        args: &'a [E],
        /// Optional resolved result type (used for `PG_ARRAY` and `PG_ARRAY_INDEX`).
        result_type: Option<DataType>,
        /// Whether any argument is statically `DataType::Array(_)` (ensures multidimensional
        /// `ARRAY[null_arr_col]` raises `2202E` identically in indexes and queries).
        has_array_arg: bool,
        /// Optional static element type of `args[0]` when `args[0]` is an array (used by
        /// `PG_ARRAY_INDEX` text fallback and `ARRAY_POSITION`).
        first_arg_array_elem: Option<DataType>,
    },
}

/// Adapter implemented by an evaluator context (`IndexEvalCtx` in `rizzdb-funcs::index_eval`,
/// `RowEvalCtx` in `rizzdb-exec::expr`) to run on the single [`eval_scalar_tree`] kernel.
pub trait ScalarExprView<E> {
    /// Active [`Resources`] (memory pool, cancellation, timezone, and enum definitions).
    fn resources(&self) -> &dyn Resources;

    /// Optional catalog/session function hook evaluated before [`eval_scalar`].
    fn try_catalog_func(&self, _name: &str, _vals: &[Value]) -> Option<Result<Value>> {
        None
    }

    /// Context label used when [`DepthBudget`] is exhausted.
    fn depth_label(&self) -> &'static str;

    /// Projects one AST node into [`ScalarNode`], evaluating any engine-specific leaf nodes.
    ///
    /// # Errors
    ///
    /// Propagates leaf evaluation errors or invalid/unlowered node errors.
    fn view<'a>(&self, expr: &'a E, budget: DepthBudget) -> Result<ScalarNode<'a, E>>;
}

/// The truth of a `WHERE`, `HAVING`, `CASE WHEN`, or partial-index condition: `NULL` is false,
/// and any non-boolean value fails with `QueryErrorKind::DatatypeMismatch` naming `clause`.
///
/// # Errors
///
/// Returns `DatatypeMismatch` when `val` is neither `Bool` nor `Null`.
pub fn expect_bool_condition(val: Value, clause: &str) -> Result<bool> {
    match val {
        Value::Bool(b) => Ok(b),
        Value::Null => Ok(false),
        other => Err(Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!(
                "{clause} condition must be boolean, found {:?}",
                value_data_type(&other)
            ),
        )),
    }
}

/// Casts `v` to `target` under `rc` (enforcing cancellation, `MAX_SCALAR_STRING_BYTES`, active
/// `QueryMemoryPool`, `TimeZone`, and `EnumDef` lookups).
///
/// # Errors
///
/// Returns the cast's SQL error, `MemoryBudgetExceeded`, or cancellation.
pub fn cast_value(v: Value, target: &CastTarget, rc: &dyn Resources) -> Result<Value> {
    let mut held = Reservation::new(rc);
    let metered = rc.metered();
    let mut cancel = || rc.check_cancel();
    let mut reserve = |bytes: usize| {
        if bytes > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: bytes,
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        if metered {
            held.grow(bytes)?;
        }
        Ok(())
    };
    let enum_lookup = |id| rc.enum_def(id);
    let mut ctx = CastContext::with_hooks(MAX_SCALAR_STRING_BYTES, &mut cancel, &mut reserve)
        .with_time_zone(rc.time_zone())
        .with_enum_lookup(&enum_lookup);
    CastRegistry::cast(v, target, &mut ctx)
}

/// Evaluates `expr` using [`ScalarExprView`] under an explicit recursion [`DepthBudget`].
///
/// # Errors
///
/// Returns the expression's SQL error, depth exhaustion, `MemoryBudgetExceeded`, or cancellation.
pub fn eval_scalar_tree<E, V: ScalarExprView<E>>(
    ctx: &V,
    expr: &E,
    budget: DepthBudget,
) -> Result<Value> {
    let budget = budget.enter("depth", || ctx.depth_label().to_owned())?;
    let rc = ctx.resources();
    rc.check_cancel()?;
    let node = ctx.view(expr, budget)?;
    eval_scalar_node(ctx, node, budget)
}

fn eval_scalar_node<E, V: ScalarExprView<E>>(
    ctx: &V,
    node: ScalarNode<'_, E>,
    budget: DepthBudget,
) -> Result<Value> {
    let rc = ctx.resources();
    match node {
        ScalarNode::Value(v) => Ok(v),
        ScalarNode::Cast {
            expr: inner,
            target,
            is_tz_to_text,
        } => {
            let v = eval_scalar_tree(ctx, inner, budget)?;
            if is_tz_to_text && let Some(tz) = v.format_pg_tz_str_in(rc.time_zone()) {
                return cast_value(Value::text(&tz), target, rc);
            }
            cast_value(v, target, rc)
        }
        ScalarNode::Neg(inner) => match eval_scalar_tree(ctx, inner, budget)? {
            Value::Null => Ok(Value::Null),
            Value::Int16(x) => x
                .checked_neg()
                .map(Value::Int16)
                .ok_or(Error::NumericOverflow),
            Value::Int32(x) => x
                .checked_neg()
                .map(Value::Int32)
                .ok_or(Error::NumericOverflow),
            Value::Int64(x) => x
                .checked_neg()
                .map(Value::Int64)
                .ok_or(Error::NumericOverflow),
            Value::Float32(f) => Ok(Value::float32(-f.get())),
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
        ScalarNode::BinOp {
            op,
            lhs,
            rhs,
            result_type,
        } => eval_arith_chain(ctx, op, lhs, rhs, result_type, budget),
        ScalarNode::Cmp { op, lhs, rhs } => {
            let lv = eval_scalar_tree(ctx, lhs, budget)?;
            let rv = eval_scalar_tree(ctx, rhs, budget)?;
            if (matches!(lv, Value::Json(_)) || matches!(rv, Value::Json(_)))
                && !matches!(op, CmpOp::Eq | CmpOp::Ne)
            {
                return Err(invalid("Json supports only = and <>"));
            }
            Ok(match lv.sql_cmp_mixed_in_tz(&rv, rc.time_zone())? {
                None => Value::Null,
                Some(ord) => Value::Bool(op.holds(ord)),
            })
        }
        ScalarNode::And(a, b) => {
            let lv = eval_scalar_tree(ctx, a, budget)?;
            if lv == Value::Bool(false) {
                return Ok(Value::Bool(false));
            }
            if !matches!(lv, Value::Bool(true) | Value::Null) {
                return Err(invalid("AND needs boolean operands"));
            }
            let rv = eval_scalar_tree(ctx, b, budget)?;
            Ok(match (lv, rv) {
                (_, Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("AND needs boolean operands")),
            })
        }
        ScalarNode::Or(a, b) => {
            let lv = eval_scalar_tree(ctx, a, budget)?;
            if lv == Value::Bool(true) {
                return Ok(Value::Bool(true));
            }
            if !matches!(lv, Value::Bool(false) | Value::Null) {
                return Err(invalid("OR needs boolean operands"));
            }
            let rv = eval_scalar_tree(ctx, b, budget)?;
            Ok(match (lv, rv) {
                (_, Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("OR needs boolean operands")),
            })
        }
        ScalarNode::Not(a) => match eval_scalar_tree(ctx, a, budget)? {
            Value::Bool(b) => Ok(Value::Bool(!b)),
            Value::Null => Ok(Value::Null),
            _ => Err(invalid("NOT needs a boolean operand")),
        },
        ScalarNode::IsNull(a) => Ok(Value::Bool(
            eval_scalar_tree(ctx, a, budget)? == Value::Null,
        )),
        ScalarNode::Like {
            expr: subj,
            pattern,
            negated,
        } => {
            let s = eval_scalar_tree(ctx, subj, budget)?;
            let p = eval_scalar_tree(ctx, pattern, budget)?;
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
                    let m = pat.matches_with_cancel(s, &mut || rc.check_cancel())?;
                    Ok(Value::Bool(m ^ negated))
                }
                _ => Ok(Value::Null),
            }
        }
        ScalarNode::InList {
            expr: subj,
            values,
            negated,
        } => {
            let lv = eval_scalar_tree(ctx, subj, budget)?;
            if values.is_empty() {
                return Ok(Value::Bool(negated));
            }
            if lv == Value::Null {
                return Ok(Value::Null);
            }
            let tz = rc.time_zone();
            let mut saw_null = false;
            for item in values {
                match lv.sql_cmp_mixed_in_tz(item, tz)? {
                    None => saw_null = true,
                    Some(Ordering::Equal) => return Ok(Value::Bool(!negated)),
                    Some(_) => {}
                }
            }
            if saw_null {
                Ok(Value::Null)
            } else {
                Ok(Value::Bool(negated))
            }
        }
        ScalarNode::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op_expr) = operand {
                let ov = eval_scalar_tree(ctx, op_expr, budget)?;
                if ov != Value::Null {
                    let tz = rc.time_zone();
                    for (when_expr, then_expr) in branches {
                        let wv = eval_scalar_tree(ctx, when_expr, budget)?;
                        if ov.sql_cmp_mixed_in_tz(&wv, tz)? == Some(Ordering::Equal) {
                            return eval_scalar_tree(ctx, then_expr, budget);
                        }
                    }
                }
            } else {
                for (when_expr, then_expr) in branches {
                    let cond = eval_scalar_tree(ctx, when_expr, budget)?;
                    if expect_bool_condition(cond, "CASE WHEN")? {
                        return eval_scalar_tree(ctx, then_expr, budget);
                    }
                }
            }
            match else_expr {
                Some(el) => eval_scalar_tree(ctx, el, budget),
                None => Ok(Value::Null),
            }
        }
        ScalarNode::Func {
            name,
            args,
            result_type,
            has_array_arg,
            first_arg_array_elem,
        } => eval_scalar_func(
            ctx,
            name,
            args,
            result_type,
            has_array_arg,
            first_arg_array_elem,
            budget,
        ),
    }
}

/// Folds a left-deep arithmetic spine `((a op b) op c) ...` iteratively in a single stack frame.
#[inline(never)]
fn eval_arith_chain<E, V: ScalarExprView<E>>(
    ctx: &V,
    first_op: NumericOp,
    first_lhs: &E,
    first_rhs: &E,
    first_result_type: Option<DataType>,
    budget: DepthBudget,
) -> Result<Value> {
    let rc = ctx.resources();
    let mut spine = vec![(first_op, first_rhs, first_result_type)];
    let mut cur = first_lhs;
    let first_val = loop {
        rc.check_cancel()?;
        match ctx.view(cur, budget)? {
            ScalarNode::BinOp {
                op,
                lhs,
                rhs,
                result_type,
            } => {
                spine.push((op, rhs, result_type));
                cur = lhs;
            }
            other => break eval_scalar_node(ctx, other, budget)?,
        }
    };
    let mut acc = first_val;
    for (op, rhs, result_type) in spine.into_iter().rev() {
        rc.check_cancel()?;
        let rv = eval_scalar_tree(ctx, rhs, budget)?;
        acc = Value::eval_numeric_arith_to_in_tz(op, acc, rv, result_type, rc.time_zone())?;
    }
    Ok(acc)
}

#[inline(never)]
fn eval_scalar_func<E, V: ScalarExprView<E>>(
    ctx: &V,
    name: &str,
    args: &[E],
    result_type: Option<DataType>,
    has_array_arg: bool,
    first_arg_array_elem: Option<DataType>,
    budget: DepthBudget,
) -> Result<Value> {
    let rc = ctx.resources();
    if name == "CONCAT_OP" && args.len() == 2 {
        let mut rhs_stack = vec![&args[1]];
        let mut cur = &args[0];
        let mut acc = loop {
            rc.check_cancel()?;
            match ctx.view(cur, budget)? {
                ScalarNode::Func {
                    name: "CONCAT_OP",
                    args: next_args,
                    ..
                } if next_args.len() == 2 => {
                    rhs_stack.push(&next_args[1]);
                    cur = &next_args[0];
                }
                other => break eval_scalar_node(ctx, other, budget)?,
            }
        };
        while let Some(rhs_expr) = rhs_stack.pop() {
            rc.check_cancel()?;
            let rhs = eval_scalar_tree(ctx, rhs_expr, budget)?;
            acc = eval_scalar("CONCAT_OP", &[acc, rhs], rc)?;
        }
        return Ok(acc);
    }
    if name == "COALESCE" {
        if args.is_empty() {
            return Err(invalid("COALESCE requires at least 1 argument"));
        }
        for a in args {
            let v = eval_scalar_tree(ctx, a, budget)?;
            if v != Value::Null {
                return Ok(v);
            }
        }
        return Ok(Value::Null);
    }
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        vals.push(eval_scalar_tree(ctx, a, budget)?);
    }
    if name == "PG_ARRAY" {
        let is_multidim = has_array_arg || vals.iter().any(|v| matches!(v, Value::Array(_)));
        let elem = match result_type {
            Some(DataType::Array(e)) => e,
            _ if is_multidim => vals
                .iter()
                .find_map(|v| match v {
                    Value::Array(a) => Some(a.elem_type()),
                    _ => None,
                })
                .unwrap_or(ArrayElemType::Text),
            _ => infer_array_elem_type(&vals),
        };
        return if is_multidim {
            build_multidim_array(rc, elem, &vals)
        } else {
            build_pg_array_values(rc, elem, &vals)
        };
    }
    if name == "PG_ARRAY_INDEX" {
        if vals.len() != 2 {
            return Err(invalid("array subscript requires 2 operands"));
        }
        let Some(i) = vals[1].as_i64() else {
            return Ok(Value::Null);
        };
        let Ok(idx) = i32::try_from(i) else {
            return Ok(Value::Null);
        };
        return match &vals[0] {
            Value::Array(a) => a.subscript(&[idx]),
            Value::Text(raw) => {
                let elem_dt = first_arg_array_elem
                    .or(result_type)
                    .unwrap_or(DataType::Text);
                eval_array_subscript_text(rc, raw, elem_dt, idx)
            }
            _ => Ok(Value::Null),
        };
    }
    if name == "ARRAY_POSITION" {
        let elem_dt = first_arg_array_elem.or_else(|| {
            vals.first().and_then(|v| match v {
                Value::Array(a) => Some(a.elem_type().to_data_type()),
                _ => None,
            })
        });
        return eval_array_position(&vals, elem_dt, rc);
    }
    if let Some(out) = ctx.try_catalog_func(name, &vals) {
        return out;
    }
    eval_scalar(name, &vals, rc)
}

/// Evaluates a SQL row-value comparison `(l1, ..., lk) op (r1, ..., rk)` using PostgreSQL
/// lexicographic three-valued logic.
///
/// # Errors
///
/// Propagates element evaluation errors, type mismatches, or JSON ordering rejections.
#[inline(never)]
pub fn eval_row_compare_tree<E, V: ScalarExprView<E>>(
    ctx: &V,
    op: CmpOp,
    lhs: &[E],
    rhs: &[E],
    budget: DepthBudget,
) -> Result<Value> {
    let tz = ctx.resources().time_zone();
    for (l, r) in lhs.iter().zip(rhs.iter()) {
        let lv = eval_scalar_tree(ctx, l, budget)?;
        let rv = eval_scalar_tree(ctx, r, budget)?;
        if matches!(lv, Value::Json(_)) || matches!(rv, Value::Json(_)) {
            return Err(invalid("Json supports only = and <>"));
        }
        match lv.sql_cmp_mixed_in_tz(&rv, tz)? {
            None => return Ok(Value::Null),
            Some(Ordering::Equal) => continue,
            Some(ord) => return Ok(Value::Bool(op.holds(ord))),
        }
    }
    Ok(Value::Bool(op.holds(Ordering::Equal)))
}

/// Evaluates a SQL row-value `IN` / `NOT IN` list `(l1, ..., lk) [NOT] IN ((r11, ...), ...)` using
/// PostgreSQL three-valued logic.
///
/// # Errors
///
/// Propagates element evaluation errors, type mismatches, or cancellation.
#[inline(never)]
pub fn eval_row_in_list_tree<E, V: ScalarExprView<E>>(
    ctx: &V,
    lhs: &[E],
    rows: &[Vec<E>],
    negated: bool,
    budget: DepthBudget,
) -> Result<Value> {
    let rc = ctx.resources();
    let mut lhs_vals = Vec::with_capacity(lhs.len());
    for ex in lhs {
        lhs_vals.push(eval_scalar_tree(ctx, ex, budget)?);
    }
    let tz = rc.time_zone();
    let mut list_saw_null = false;
    for rhs_row in rows {
        rc.check_cancel()?;
        let mut row_saw_null = false;
        let mut unequal = false;
        for (lv, r_expr) in lhs_vals.iter().zip(rhs_row.iter()) {
            let rv = eval_scalar_tree(ctx, r_expr, budget)?;
            match lv.sql_cmp_mixed_in_tz(&rv, tz)? {
                Some(Ordering::Equal) => {}
                Some(_) => {
                    unequal = true;
                    break;
                }
                None => row_saw_null = true,
            }
        }
        if !unequal {
            if !row_saw_null {
                return Ok(Value::Bool(!negated));
            }
            list_saw_null = true;
        }
    }
    if list_saw_null {
        Ok(Value::Null)
    } else {
        Ok(Value::Bool(negated))
    }
}
