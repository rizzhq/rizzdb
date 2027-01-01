//! One evaluator of the bound expression IR (ADR-0079): a `TypedExpr` over a row of values,
//! with parameters, memory and cancellation from an [`Env`] (ADR-0080).

use std::cmp::Ordering;

use rizzdb_core::ast::CmpOp;
use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{CastContext, CastRegistry, CastTarget, DataType, Error, Result, Value};
use rizzdb_sql::TypedExpr;

use crate::funcs::MAX_SCALAR_STRING_BYTES;

/// The old engine's evaluator of the functions that read the system catalog; `None` for any
/// other name.
pub type CatalogFuncs = dyn Fn(&str, &[Value]) -> Option<Result<Value>>;

/// Borrowed or reference-counted reference carried by [`Env`], letting streaming pull iterators
/// (such as `LateralJoin` and `WithCtes`) own per-row parameter, scan-filter, or CTE bindings
/// without eager spooling while keeping borrowed frames zero-allocation.
pub enum EnvRef<'a, T: ?Sized> {
    /// Zero-allocation borrow from an enclosing frame.
    Borrowed(&'a T),
    /// Reference-counted ownership for streaming iterators that outlive a local frame.
    Shared(std::rc::Rc<T>),
}

impl<T: ?Sized> Clone for EnvRef<'_, T> {
    fn clone(&self) -> Self {
        match self {
            Self::Borrowed(r) => Self::Borrowed(r),
            Self::Shared(rc) => Self::Shared(std::rc::Rc::clone(rc)),
        }
    }
}

impl<T: ?Sized> std::ops::Deref for EnvRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        match self {
            Self::Borrowed(r) => r,
            Self::Shared(rc) => rc,
        }
    }
}

/// What an evaluation reads besides the row: parameter values (`$1` is `params[0]`), the
/// statement's resources and, for the old engine, its catalog functions.
#[derive(Clone)]
pub struct Env<'a> {
    /// Parameter values.
    pub params: EnvRef<'a, [Value]>,
    /// Memory, cancellation and statement time.
    pub rc: &'a dyn Resources,
    /// The old engine's catalog functions.
    pub catalog_funcs: Option<&'a CatalogFuncs>,
    /// The table scans' filters with their parameter ranges, by scan number, each made from
    /// `params` at the scan's first read; empty where `params` are not the statement's.
    pub scans: &'a [std::cell::OnceCell<crate::storage::ScanFilters>],
    /// Materialized and recursive CTE spools keyed by CTE name.
    pub cte_tables:
        Option<EnvRef<'a, rizzdb_core::FxMap<String, std::sync::Arc<crate::subquery::CteSpool>>>>,
    /// Lazily evaluated uncorrelated subquery arena for the active `WithInitPlans` scope.
    pub(crate) init_plans: Option<std::rc::Rc<dyn crate::subquery::InitPlanLookup + 'a>>,
}

impl<'a> Env<'a> {
    /// Builds a standalone expression evaluation environment (no active scans, CTEs, or
    /// `InitPlan` arena).
    #[must_use]
    pub fn new(
        params: &'a [Value],
        rc: &'a dyn Resources,
        catalog_funcs: Option<&'a CatalogFuncs>,
    ) -> Self {
        Self {
            params: EnvRef::Borrowed(params),
            rc,
            catalog_funcs,
            scans: &[],
            cte_tables: None,
            init_plans: None,
        }
    }

    pub(crate) fn eval_init_scalar(&self, id: rizzdb_sql::InitPlanId) -> Result<Value> {
        let arena = self.init_plans.as_deref().ok_or_else(|| {
            invalid(format!(
                "InitPlan slot #{} evaluated without active InitPlanArena",
                id.0
            ))
        })?;
        arena.eval_scalar(id)
    }

    pub(crate) fn eval_init_in(
        &self,
        id: rizzdb_sql::InitPlanId,
        lhs: &Value,
        negated: bool,
    ) -> Result<Value> {
        let arena = self.init_plans.as_deref().ok_or_else(|| {
            invalid(format!(
                "InitIn slot #{} evaluated without active InitPlanArena",
                id.0
            ))
        })?;
        arena.eval_in(id, lhs, negated)
    }

    pub(crate) fn eval_init_row_in(
        &self,
        id: rizzdb_sql::InitPlanId,
        lhs: &[Value],
        negated: bool,
    ) -> Result<Value> {
        let arena = self.init_plans.as_deref().ok_or_else(|| {
            invalid(format!(
                "InitRowIn slot #{} evaluated without active InitPlanArena",
                id.0
            ))
        })?;
        arena.eval_row_in(id, lhs, negated)
    }
}

fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: msg.into(),
    }
}

fn value_data_type(v: &Value) -> Option<DataType> {
    rizzdb_core::ast::BoundExpr::Literal(v.clone()).data_type()
}

/// The truth of a `WHERE`, `HAVING` or `CASE WHEN` condition: `NULL` is false, and a value
/// that is not boolean is an error naming `clause`.
///
/// # Errors
///
/// A non-boolean value.
pub fn expect_bool_condition(val: Value, clause: &str) -> Result<bool> {
    match val {
        Value::Bool(b) => Ok(b),
        Value::Null => Ok(false),
        other => Err(Error::query_error(
            rizzdb_core::QueryErrorKind::DatatypeMismatch,
            format!(
                "{clause} condition must be boolean, found {:?}",
                value_data_type(&other)
            ),
        )),
    }
}

/// Casts `v` to `target`, charging what the cast builds to `rc`.
///
/// # Errors
///
/// The cast's SQL error, `MemoryBudgetExceeded` or the cancel reason.
pub fn cast(v: Value, target: &CastTarget, rc: &dyn Resources) -> Result<Value> {
    let mut held = Reservation::new(rc);
    let metered = rc.metered();
    let mut cancel = || rc.check_cancel();
    let mut reserve = |bytes: usize| if metered { held.grow(bytes) } else { Ok(()) };
    let enum_lookup = |id| rc.enum_def(id);
    let mut ctx = CastContext::with_hooks(MAX_SCALAR_STRING_BYTES, &mut cancel, &mut reserve)
        .with_time_zone(rc.time_zone())
        .with_enum_lookup(&enum_lookup);
    CastRegistry::cast(v, target, &mut ctx)
}

/// Maximum recursion depth for [`eval_row`] (2x the SQL parser's `Limit::ExprDepth`; left-deep
/// arithmetic chains evaluate iteratively via `eval_arith_chain`, so every valid parsed query
/// evaluates identically while programmatic deep trees fail cleanly even on 2 MiB debug stacks).
pub const EVAL_MAX_DEPTH: usize = 128;

/// Evaluates `expr` over `row`; a correlated column of depth `d` reads `outer_rows[d - 1]`.
///
/// # Errors
///
/// The expression's SQL error, `MemoryBudgetExceeded` or the cancel reason.
pub fn eval_row(
    expr: &TypedExpr,
    row: &[Value],
    outer_rows: &[&[Value]],
    env: &Env<'_>,
) -> Result<Value> {
    eval_row_with_budget(
        expr,
        row,
        outer_rows,
        env,
        rizzdb_core::DepthBudget::new(EVAL_MAX_DEPTH),
    )
}

/// Evaluates `expr` over `row` under an explicit recursion [`rizzdb_core::DepthBudget`].
///
/// # Errors
///
/// The expression's SQL error, `InvalidQuery` when `budget` is exhausted, `MemoryBudgetExceeded`,
/// or the cancel reason.
pub fn eval_row_with_budget(
    expr: &TypedExpr,
    row: &[Value],
    outer_rows: &[&[Value]],
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Value> {
    let budget = budget.enter("depth", || "expression evaluation".to_owned())?;
    env.rc.check_cancel()?;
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
        TypedExpr::Param { index, .. } => env
            .params
            .get(index.wrapping_sub(1))
            .cloned()
            .ok_or_else(|| invalid(format!("no value for parameter ${index}"))),
        TypedExpr::Cast { expr, target } => {
            let v = eval_row_with_budget(expr, row, outer_rows, env, budget)?;
            if expr.describe_data_type() == Some(DataType::Timestamptz)
                && matches!(
                    target,
                    CastTarget::Scalar {
                        data_type: DataType::Text,
                        ..
                    }
                )
                && let Some(tz) = v.format_pg_tz_str_in(env.rc.time_zone())
            {
                return cast(Value::text(&tz), target, env.rc);
            }
            cast(v, target, env.rc)
        }
        TypedExpr::Neg { expr, .. } => {
            match eval_row_with_budget(expr, row, outer_rows, env, budget)? {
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
            }
        }
        TypedExpr::BinOp { .. } => eval_arith_chain(expr, row, outer_rows, env, budget),
        TypedExpr::Cmp { op, lhs, rhs } => {
            let lv = eval_row_with_budget(lhs, row, outer_rows, env, budget)?;
            let rv = eval_row_with_budget(rhs, row, outer_rows, env, budget)?;
            if (matches!(lv, Value::Json(_)) || matches!(rv, Value::Json(_)))
                && !matches!(op, CmpOp::Eq | CmpOp::Ne)
            {
                return Err(invalid("Json supports only = and <>"));
            }
            Ok(match lv.sql_cmp_mixed_in_tz(&rv, env.rc.time_zone())? {
                None => Value::Null,
                Some(ord) => Value::Bool(op.holds(ord)),
            })
        }
        TypedExpr::And(a, b) => {
            let lv = eval_row_with_budget(a, row, outer_rows, env, budget)?;
            if lv == Value::Bool(false) {
                return Ok(Value::Bool(false));
            }
            if !matches!(lv, Value::Bool(true) | Value::Null) {
                return Err(invalid("AND needs boolean operands"));
            }
            let rv = eval_row_with_budget(b, row, outer_rows, env, budget)?;
            Ok(match (lv, rv) {
                (_, Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("AND needs boolean operands")),
            })
        }
        TypedExpr::Or(a, b) => {
            let lv = eval_row_with_budget(a, row, outer_rows, env, budget)?;
            if lv == Value::Bool(true) {
                return Ok(Value::Bool(true));
            }
            if !matches!(lv, Value::Bool(false) | Value::Null) {
                return Err(invalid("OR needs boolean operands"));
            }
            let rv = eval_row_with_budget(b, row, outer_rows, env, budget)?;
            Ok(match (lv, rv) {
                (_, Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("OR needs boolean operands")),
            })
        }
        TypedExpr::Not(a) => match eval_row_with_budget(a, row, outer_rows, env, budget)? {
            Value::Bool(b) => Ok(Value::Bool(!b)),
            Value::Null => Ok(Value::Null),
            _ => Err(invalid("NOT needs a boolean operand")),
        },
        TypedExpr::IsNull(a) => Ok(Value::Bool(
            eval_row_with_budget(a, row, outer_rows, env, budget)? == Value::Null,
        )),
        TypedExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let s = eval_row_with_budget(expr, row, outer_rows, env, budget)?;
            let p = eval_row_with_budget(pattern, row, outer_rows, env, budget)?;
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
                    let m = pat.matches_with_cancel(s, &mut || env.rc.check_cancel())?;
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
            let lv = eval_row_with_budget(expr, row, outer_rows, env, budget)?;
            values.eval_in_tz(&lv, *negated, env.rc.time_zone())
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            if let Some(op_expr) = operand {
                let ov = eval_row_with_budget(op_expr, row, outer_rows, env, budget)?;
                if ov != Value::Null {
                    for (when_expr, then_expr) in branches {
                        let wv = eval_row_with_budget(when_expr, row, outer_rows, env, budget)?;
                        if ov.sql_cmp_mixed_in_tz(&wv, env.rc.time_zone())? == Some(Ordering::Equal)
                        {
                            return eval_row_with_budget(then_expr, row, outer_rows, env, budget);
                        }
                    }
                }
            } else {
                for (when_expr, then_expr) in branches {
                    let cond = eval_row_with_budget(when_expr, row, outer_rows, env, budget)?;
                    if expect_bool_condition(cond, "CASE WHEN")? {
                        return eval_row_with_budget(then_expr, row, outer_rows, env, budget);
                    }
                }
            }
            match else_expr {
                Some(el) => eval_row_with_budget(el, row, outer_rows, env, budget),
                None => Ok(Value::Null),
            }
        }
        TypedExpr::Func { name, args, ty } => {
            if name == "CONCAT_OP" && args.len() == 2 {
                let mut rhs_stack = vec![&args[1]];
                let mut cur = &args[0];
                while let TypedExpr::Func {
                    name: next_name,
                    args: next_args,
                    ..
                } = cur
                    && next_name == "CONCAT_OP"
                    && next_args.len() == 2
                {
                    env.rc.check_cancel()?;
                    rhs_stack.push(&next_args[1]);
                    cur = &next_args[0];
                }
                let mut acc = eval_row_with_budget(cur, row, outer_rows, env, budget)?;
                while let Some(rhs_expr) = rhs_stack.pop() {
                    env.rc.check_cancel()?;
                    let rhs = eval_row_with_budget(rhs_expr, row, outer_rows, env, budget)?;
                    acc = crate::funcs::eval_scalar("CONCAT_OP", &[acc, rhs], env.rc)?;
                }
                return Ok(acc);
            }
            if name == "COALESCE" {
                if args.is_empty() {
                    return Err(invalid("COALESCE requires at least 1 argument"));
                }
                for a in args {
                    let v = eval_row_with_budget(a, row, outer_rows, env, budget)?;
                    if v != Value::Null {
                        return Ok(v);
                    }
                }
                return Ok(Value::Null);
            }
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval_row_with_budget(a, row, outer_rows, env, budget)?);
            }
            if name == "PG_ARRAY"
                && args
                    .iter()
                    .any(|a| a.describe_data_type().is_some_and(DataType::is_array))
            {
                let elem = match ty.as_data_type() {
                    Some(DataType::Array(e)) => e,
                    _ => vals
                        .iter()
                        .find_map(|v| match v {
                            Value::Array(a) => Some(a.elem_type()),
                            _ => None,
                        })
                        .unwrap_or(rizzdb_core::ArrayElemType::Text),
                };
                return crate::funcs::build_multidim_array(env.rc, elem, &vals);
            }
            if name == "PG_ARRAY" {
                let elem = match ty.as_data_type() {
                    Some(DataType::Array(e)) => e,
                    _ => crate::funcs::infer_array_elem_type(&vals),
                };
                return crate::funcs::build_pg_array_values(env.rc, elem, &vals);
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
                        let elem_dt = args
                            .first()
                            .and_then(TypedExpr::describe_data_type)
                            .and_then(DataType::array_elem)
                            .or_else(|| ty.as_data_type())
                            .unwrap_or(DataType::Text);
                        crate::funcs::eval_array_subscript_text(env.rc, raw, elem_dt, idx)
                    }
                    _ => Ok(Value::Null),
                };
            }
            if name == "ARRAY_POSITION" {
                let elem_dt = args
                    .first()
                    .and_then(TypedExpr::describe_data_type)
                    .and_then(DataType::array_elem);
                return crate::funcs::eval_array_position(&vals, elem_dt, env.rc);
            }
            if let Some(hook) = env.catalog_funcs
                && let Some(out) = hook(name, &vals)
            {
                return out;
            }
            crate::funcs::eval_scalar(name, &vals, env.rc)
        }
        TypedExpr::Agg { .. } => Err(invalid(
            "unexpected unlowered aggregate in typed expression",
        )),
        TypedExpr::Window { .. } => Err(invalid(
            "unexpected unlowered window function in typed expression",
        )),
        TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::RowInSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => Err(invalid(
            "unmaterialized subquery in typed expression evaluation",
        )),
        TypedExpr::RowCompare { op, lhs, rhs } => {
            eval_row_compare(*op, lhs, rhs, row, outer_rows, env, budget)
        }
        TypedExpr::RowInList { lhs, rows, negated } => {
            eval_row_in_list(lhs, rows, *negated, row, outer_rows, env, budget)
        }
        TypedExpr::RowInSet {
            exprs,
            values,
            negated,
        } => {
            let mut vals = Vec::with_capacity(exprs.len());
            for ex in exprs {
                vals.push(eval_row_with_budget(ex, row, outer_rows, env, budget)?);
            }
            values.eval_in_tz(&vals, *negated, env.rc.time_zone())
        }
        TypedExpr::InitPlan { id, .. } => env.eval_init_scalar(*id),
        TypedExpr::InitIn {
            id, expr, negated, ..
        } => {
            let lv = eval_row_with_budget(expr, row, outer_rows, env, budget)?;
            env.eval_init_in(*id, &lv, *negated)
        }
        TypedExpr::InitRowIn {
            id, exprs, negated, ..
        } => {
            let mut vals = Vec::with_capacity(exprs.len());
            for ex in exprs {
                vals.push(eval_row_with_budget(ex, row, outer_rows, env, budget)?);
            }
            env.eval_init_row_in(*id, &vals, *negated)
        }
    }
}

#[inline(never)]
fn eval_row_compare(
    op: CmpOp,
    lhs: &[TypedExpr],
    rhs: &[TypedExpr],
    row: &[Value],
    outer_rows: &[&[Value]],
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Value> {
    for (l, r) in lhs.iter().zip(rhs.iter()) {
        let lv = eval_row_with_budget(l, row, outer_rows, env, budget)?;
        let rv = eval_row_with_budget(r, row, outer_rows, env, budget)?;
        if matches!(lv, Value::Json(_)) || matches!(rv, Value::Json(_)) {
            return Err(invalid("Json supports only = and <>"));
        }
        match lv.sql_cmp_mixed_in_tz(&rv, env.rc.time_zone())? {
            None => return Ok(Value::Null),
            Some(Ordering::Equal) => continue,
            Some(ord) => return Ok(Value::Bool(op.holds(ord))),
        }
    }
    Ok(Value::Bool(op.holds(Ordering::Equal)))
}

#[inline(never)]
fn eval_row_in_list(
    lhs: &[TypedExpr],
    rows: &[Vec<TypedExpr>],
    negated: bool,
    row: &[Value],
    outer_rows: &[&[Value]],
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Value> {
    let mut lhs_vals = Vec::with_capacity(lhs.len());
    for ex in lhs {
        lhs_vals.push(eval_row_with_budget(ex, row, outer_rows, env, budget)?);
    }
    let tz = env.rc.time_zone();
    let mut list_saw_null = false;
    for rhs_row in rows {
        env.rc.check_cancel()?;
        let mut row_saw_null = false;
        let mut unequal = false;
        for (lv, r_expr) in lhs_vals.iter().zip(rhs_row.iter()) {
            let rv = eval_row_with_budget(r_expr, row, outer_rows, env, budget)?;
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

/// An arithmetic chain `((a op b) op c) ...`, folded along its left spine: a chain of any
/// length takes one stack frame, its steps in the same order and with the same types.
#[inline(never)]
fn eval_arith_chain(
    expr: &TypedExpr,
    row: &[Value],
    outer_rows: &[&[Value]],
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Value> {
    let mut spine = Vec::new();
    let mut node = expr;
    while let TypedExpr::BinOp { op, lhs, rhs, ty } = node {
        spine.push((*op, &**rhs, *ty));
        node = lhs;
    }
    let mut acc = eval_row_with_budget(node, row, outer_rows, env, budget)?;
    for (op, rhs, ty) in spine.into_iter().rev() {
        let rv = eval_row_with_budget(rhs, row, outer_rows, env, budget)?;
        acc = Value::eval_numeric_arith_to_in_tz(
            op.numeric_op(),
            acc,
            rv,
            ty.as_data_type(),
            env.rc.time_zone(),
        )?;
    }
    Ok(acc)
}
