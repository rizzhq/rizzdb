//! Deterministic, pure row-expression evaluator for partial and expression ordered indexes
//! (`docs/internals/indexes-and-segments.md`).
//!
//! Used by `rizzdb-index`, `rizzdb-txn`, and `rizzdb-store` so live writes, MVCC overlays, online
//! background backfills, WAL crash recovery, and offline `VERIFY` compute identical index keys
//! and partial predicates without depending on `rizzdb-sql` or session state (`ADR-0058`).

use std::cmp::Ordering;

use rizzdb_core::ast::CmpOp;
use rizzdb_core::ctx::Unmetered;
use rizzdb_core::{
    CastContext, CastRegistry, CastTarget, DataType, DepthBudget, Error, IndexExpr, IndexKey,
    MAX_INDEX_EXPR_DEPTH, QueryErrorKind, Result, Value,
};

use crate::{
    MAX_SCALAR_STRING_BYTES, build_multidim_array, build_pg_array_values, eval_array_position,
    eval_array_subscript_text, eval_scalar, infer_array_elem_type, invalid, value_data_type,
};

/// Fixed UTC, catalog-free, deterministic [`rizzdb_core::ctx::Resources`] context for `IMMUTABLE`
/// index expression evaluation (`docs/internals/indexes-and-segments.md`).
const PURE_RC: Unmetered = Unmetered { micros: 0 };

/// Evaluates an [`IndexExpr`] over a single table `row` (indexed by `ColumnId::index()`).
///
/// # Errors
///
/// Returns SQL runtime errors (such as division by zero, numeric overflow, invalid cast, or
/// invalid regex) or depth exhaustion.
pub fn eval_index_expr(expr: &IndexExpr, row: &[Value]) -> Result<Value> {
    eval_with_budget(expr, row, DepthBudget::new(MAX_INDEX_EXPR_DEPTH + 4))
}

/// Evaluates a partial-index `WHERE` predicate over `row`.
///
/// Returns `Ok(true)` iff the predicate evaluates to `Value::Bool(true)`, `Ok(false)` for
/// `Value::Bool(false)` or `Value::Null`, and an error for any non-boolean value (`docs/internals/indexes-and-segments.md`).
///
/// # Errors
///
/// Propagates evaluation errors or `DatatypeMismatch` if the predicate yields a non-boolean.
pub fn eval_index_predicate(predicate: &IndexExpr, row: &[Value]) -> Result<bool> {
    match eval_index_expr(predicate, row)? {
        Value::Bool(true) => Ok(true),
        Value::Bool(false) | Value::Null => Ok(false),
        other => Err(Error::query_error(
            QueryErrorKind::DatatypeMismatch,
            format!(
                "index predicate must be boolean, found {:?}",
                value_data_type(&other)
            ),
        )),
    }
}

/// Evaluates a partial/expression ordered index's key tuple for `row` (`docs/internals/indexes-and-segments.md`).
///
/// Evaluates `predicate` **before** any key expression: when `predicate` evaluates to `FALSE` or
/// `NULL`, returns `Ok(None)` immediately without evaluating key expressions (preventing
/// division-by-zero or domain errors on excluded rows, matching PostgreSQL `ExecInsertIndexTuples`).
///
/// # Errors
///
/// Propagates predicate or key expression evaluation errors.
pub fn eval_index_tuple(
    keys: &[IndexKey],
    predicate: Option<&IndexExpr>,
    row: &[Value],
) -> Result<Option<Vec<Value>>> {
    if let Some(pred) = predicate
        && !eval_index_predicate(pred, row)?
    {
        return Ok(None);
    }
    let mut tuple = Vec::with_capacity(keys.len());
    for key in keys {
        match key {
            IndexKey::Column(c) => {
                let v = row.get(c.index()).cloned().ok_or_else(|| {
                    invalid(format!(
                        "index column slot {} out of bounds (row len {})",
                        c.index(),
                        row.len()
                    ))
                })?;
                tuple.push(v);
            }
            IndexKey::Expr { expr, data_type } => {
                let mut v = eval_index_expr(expr, row)?;
                if v != Value::Null && value_data_type(&v) != Some(*data_type) {
                    v = pure_cast(v, &CastTarget::scalar(*data_type))?;
                }
                tuple.push(v);
            }
        }
    }
    Ok(Some(tuple))
}

fn pure_cast(v: Value, target: &CastTarget) -> Result<Value> {
    let mut cancel = || Ok(());
    let mut check_bytes = |bytes: usize| {
        if bytes > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: bytes,
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
        Ok(())
    };
    let mut ctx = CastContext::with_hooks(MAX_SCALAR_STRING_BYTES, &mut cancel, &mut check_bytes);
    CastRegistry::cast(v, target, &mut ctx)
}

fn eval_with_budget(expr: &IndexExpr, row: &[Value], budget: DepthBudget) -> Result<Value> {
    let budget = budget.enter("depth", || "index expression evaluation".to_owned())?;
    match expr {
        IndexExpr::Column(c) => row.get(c.index()).cloned().ok_or_else(|| {
            invalid(format!(
                "index column slot {} out of bounds (row len {})",
                c.index(),
                row.len()
            ))
        }),
        IndexExpr::Literal(v) => Ok(v.clone()),
        IndexExpr::Cast { expr, target } => {
            let v = eval_with_budget(expr, row, budget)?;
            pure_cast(v, target)
        }
        IndexExpr::Neg(inner) => match eval_with_budget(inner, row, budget)? {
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
        IndexExpr::BinOp {
            op,
            lhs,
            rhs,
            result_type,
        } => {
            let lv = eval_with_budget(lhs, row, budget)?;
            let rv = eval_with_budget(rhs, row, budget)?;
            Value::eval_numeric_arith_to(op.numeric_op(), lv, rv, *result_type)
        }
        IndexExpr::Cmp { op, lhs, rhs } => {
            let lv = eval_with_budget(lhs, row, budget)?;
            let rv = eval_with_budget(rhs, row, budget)?;
            if (matches!(lv, Value::Json(_)) || matches!(rv, Value::Json(_)))
                && !matches!(op, CmpOp::Eq | CmpOp::Ne)
            {
                return Err(invalid("Json supports only = and <>"));
            }
            Ok(match lv.sql_cmp_mixed(&rv)? {
                None => Value::Null,
                Some(ord) => Value::Bool(op.holds(ord)),
            })
        }
        IndexExpr::And(a, b) => {
            let lv = eval_with_budget(a, row, budget)?;
            if lv == Value::Bool(false) {
                return Ok(Value::Bool(false));
            }
            if !matches!(lv, Value::Bool(true) | Value::Null) {
                return Err(invalid("AND needs boolean operands"));
            }
            let rv = eval_with_budget(b, row, budget)?;
            Ok(match (lv, rv) {
                (_, Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("AND needs boolean operands")),
            })
        }
        IndexExpr::Or(a, b) => {
            let lv = eval_with_budget(a, row, budget)?;
            if lv == Value::Bool(true) {
                return Ok(Value::Bool(true));
            }
            if !matches!(lv, Value::Bool(false) | Value::Null) {
                return Err(invalid("OR needs boolean operands"));
            }
            let rv = eval_with_budget(b, row, budget)?;
            Ok(match (lv, rv) {
                (_, Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(_) | Value::Null, Value::Bool(_) | Value::Null) => Value::Null,
                _ => return Err(invalid("OR needs boolean operands")),
            })
        }
        IndexExpr::Not(a) => match eval_with_budget(a, row, budget)? {
            Value::Bool(b) => Ok(Value::Bool(!b)),
            Value::Null => Ok(Value::Null),
            _ => Err(invalid("NOT needs a boolean operand")),
        },
        IndexExpr::IsNull(a) => Ok(Value::Bool(
            eval_with_budget(a, row, budget)? == Value::Null,
        )),
        IndexExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let s = eval_with_budget(expr, row, budget)?;
            let p = eval_with_budget(pattern, row, budget)?;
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
                    Ok(Value::Bool(pat.matches(s) ^ *negated))
                }
                _ => Ok(Value::Null),
            }
        }
        IndexExpr::InList {
            expr,
            values,
            negated,
        } => {
            let lv = eval_with_budget(expr, row, budget)?;
            if values.is_empty() {
                return Ok(Value::Bool(*negated));
            }
            if lv == Value::Null {
                return Ok(Value::Null);
            }
            let mut saw_null = false;
            for item in values {
                match lv.sql_cmp_mixed(item)? {
                    None => saw_null = true,
                    Some(Ordering::Equal) => return Ok(Value::Bool(!*negated)),
                    Some(_) => {}
                }
            }
            if saw_null {
                Ok(Value::Null)
            } else {
                Ok(Value::Bool(*negated))
            }
        }
        IndexExpr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op_expr) = operand {
                let ov = eval_with_budget(op_expr, row, budget)?;
                if ov != Value::Null {
                    for (when_expr, then_expr) in branches {
                        let wv = eval_with_budget(when_expr, row, budget)?;
                        if ov.sql_cmp_mixed(&wv)? == Some(Ordering::Equal) {
                            return eval_with_budget(then_expr, row, budget);
                        }
                    }
                }
            } else {
                for (when_expr, then_expr) in branches {
                    let cond = eval_with_budget(when_expr, row, budget)?;
                    match cond {
                        Value::Bool(true) => return eval_with_budget(then_expr, row, budget),
                        Value::Bool(false) | Value::Null => {}
                        other => {
                            return Err(Error::query_error(
                                QueryErrorKind::DatatypeMismatch,
                                format!(
                                    "CASE WHEN condition must be boolean, found {:?}",
                                    value_data_type(&other)
                                ),
                            ));
                        }
                    }
                }
            }
            match else_expr {
                Some(el) => eval_with_budget(el, row, budget),
                None => Ok(Value::Null),
            }
        }
        IndexExpr::Func {
            name,
            args,
            result_type,
        } => eval_index_func(name, args, *result_type, row, budget),
    }
}

fn eval_index_func(
    name: &str,
    args: &[IndexExpr],
    result_type: Option<DataType>,
    row: &[Value],
    budget: DepthBudget,
) -> Result<Value> {
    if name == "COALESCE" {
        if args.is_empty() {
            return Err(invalid("COALESCE requires at least 1 argument"));
        }
        for a in args {
            let v = eval_with_budget(a, row, budget)?;
            if v != Value::Null {
                return Ok(v);
            }
        }
        return Ok(Value::Null);
    }
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        vals.push(eval_with_budget(a, row, budget)?);
    }
    if name == "PG_ARRAY" {
        let has_nested = vals.iter().any(|v| matches!(v, Value::Array(_)));
        let elem = match result_type {
            Some(DataType::Array(e)) => e,
            _ => {
                if has_nested {
                    vals.iter()
                        .find_map(|v| match v {
                            Value::Array(a) => Some(a.elem_type()),
                            _ => None,
                        })
                        .unwrap_or(rizzdb_core::ArrayElemType::Text)
                } else {
                    infer_array_elem_type(&vals)
                }
            }
        };
        return if has_nested {
            build_multidim_array(&PURE_RC, elem, &vals)
        } else {
            build_pg_array_values(&PURE_RC, elem, &vals)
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
                let elem_dt = result_type.unwrap_or(DataType::Text);
                eval_array_subscript_text(&PURE_RC, raw, elem_dt, idx)
            }
            _ => Ok(Value::Null),
        };
    }
    if name == "ARRAY_POSITION" {
        let elem_dt = vals.first().and_then(|v| match v {
            Value::Array(a) => Some(a.elem_type().to_data_type()),
            _ => None,
        });
        return eval_array_position(&vals, elem_dt, &PURE_RC);
    }
    eval_scalar(name, &vals, &PURE_RC)
}

#[cfg(test)]
mod tests {
    use rizzdb_core::{ColumnId, IMMUTABLE_INDEX_FUNCS, IndexArithOp, IndexExpr, IndexKey};

    use super::*;
    use crate::is_scalar;

    #[test]
    fn every_immutable_index_func_is_sorted_and_implemented() {
        for pair in IMMUTABLE_INDEX_FUNCS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "IMMUTABLE_INDEX_FUNCS must be strictly sorted: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
        for &name in &IMMUTABLE_INDEX_FUNCS {
            assert!(
                name == "COALESCE" || is_scalar(name),
                "IMMUTABLE_INDEX_FUNCS entry {name:?} is not implemented by eval_scalar"
            );
        }
    }

    #[test]
    fn predicate_evaluated_before_key_expressions_short_circuits_div_zero() {
        let pred = IndexExpr::Cmp {
            op: CmpOp::Ne,
            lhs: Box::new(IndexExpr::Column(ColumnId::ZERO)),
            rhs: Box::new(IndexExpr::Literal(Value::Int64(0))),
        };
        let keys = vec![IndexKey::Expr {
            expr: IndexExpr::BinOp {
                op: IndexArithOp::Div,
                lhs: Box::new(IndexExpr::Literal(Value::Int64(100))),
                rhs: Box::new(IndexExpr::Column(ColumnId::ZERO)),
                result_type: Some(DataType::Int64),
            },
            data_type: DataType::Int64,
        }];
        // Excluded rows (x = 0 or x = NULL) must skip key evaluation completely.
        assert_eq!(
            eval_index_tuple(&keys, Some(&pred), &[Value::Int64(0)]).unwrap(),
            None
        );
        assert_eq!(
            eval_index_tuple(&keys, Some(&pred), &[Value::Null]).unwrap(),
            None
        );
        // Included row evaluates 100 / 4 = 25.
        assert_eq!(
            eval_index_tuple(&keys, Some(&pred), &[Value::Int64(4)]).unwrap(),
            Some(vec![Value::Int64(25)])
        );
    }

    #[test]
    fn eval_expr_lower_and_in_list_and_coalesce() {
        let lower_expr = IndexExpr::Func {
            name: "LOWER".to_owned(),
            args: vec![IndexExpr::Column(ColumnId::ZERO)],
            result_type: Some(DataType::Text),
        };
        assert_eq!(
            eval_index_expr(&lower_expr, &[Value::text("Alice@Example.COM")]).unwrap(),
            Value::text("alice@example.com")
        );
        let in_pred = IndexExpr::InList {
            expr: Box::new(IndexExpr::Column(ColumnId::ZERO)),
            values: vec![Value::text("open"), Value::Null],
            negated: true,
        };
        // 'closed' NOT IN ('open', NULL) is NULL -> predicate false.
        assert!(!eval_index_predicate(&in_pred, &[Value::text("closed")]).unwrap());
        let coalesce = IndexExpr::Func {
            name: "COALESCE".to_owned(),
            args: vec![
                IndexExpr::Column(ColumnId::ZERO),
                IndexExpr::Literal(Value::text("fallback")),
            ],
            result_type: Some(DataType::Text),
        };
        assert_eq!(
            eval_index_expr(&coalesce, &[Value::Null]).unwrap(),
            Value::text("fallback")
        );
    }
}
