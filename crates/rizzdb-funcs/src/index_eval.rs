//! Deterministic, pure row-expression evaluator for partial and expression ordered indexes
//! (`docs/internals/indexes-and-segments.md`).
//!
//! Delegates all scalar expression algebra to [`crate::expr_eval::eval_scalar_tree`] over the
//! fixed-UTC, catalog-free `PURE_RC` context so live writes, MVCC overlays, online background
//! backfills, WAL crash recovery, offline `VERIFY`, and SQL query execution share one evaluator
//! without depending on `rizzdb-sql` or session state (`ADR-0058`).

use rizzdb_core::ctx::{Resources, Unmetered};
use rizzdb_core::{
    CastTarget, DataType, DepthBudget, IndexExpr, IndexKey, MAX_INDEX_EXPR_DEPTH, Result, Value,
};

use crate::expr_eval::{
    ScalarExprView, ScalarNode, cast_value, eval_scalar_tree, expect_bool_condition,
};
use crate::{invalid, value_data_type};

/// Fixed UTC, catalog-free, deterministic [`Resources`] context for `IMMUTABLE` index expression
/// evaluation (`docs/internals/indexes-and-segments.md`).
const PURE_RC: Unmetered = Unmetered { micros: 0 };

/// Evaluation context for [`IndexExpr`]: conformed row values plus optional static table column
/// types (for static `has_array_arg` parity on `ARRAY[null_array_col]`).
pub struct IndexEvalCtx<'a> {
    row: &'a [Value],
    col_types: &'a [DataType],
}

impl ScalarExprView<IndexExpr> for IndexEvalCtx<'_> {
    fn resources(&self) -> &dyn Resources {
        &PURE_RC
    }

    fn depth_label(&self) -> &'static str {
        "index expression evaluation"
    }

    fn view<'a>(
        &self,
        expr: &'a IndexExpr,
        _budget: DepthBudget,
    ) -> Result<ScalarNode<'a, IndexExpr>> {
        Ok(match expr {
            IndexExpr::Column(c) => {
                let v = self.row.get(c.index()).cloned().ok_or_else(|| {
                    invalid(format!(
                        "index column slot {} out of bounds (row len {})",
                        c.index(),
                        self.row.len()
                    ))
                })?;
                ScalarNode::Value(v)
            }
            IndexExpr::Literal(v) => ScalarNode::Value(v.clone()),
            IndexExpr::Cast { expr, target } => ScalarNode::Cast {
                expr,
                target,
                is_tz_to_text: false,
            },
            IndexExpr::Neg(inner) => ScalarNode::Neg(inner),
            IndexExpr::BinOp {
                op,
                lhs,
                rhs,
                result_type,
            } => ScalarNode::BinOp {
                op: op.numeric_op(),
                lhs,
                rhs,
                result_type: *result_type,
            },
            IndexExpr::Cmp { op, lhs, rhs } => ScalarNode::Cmp { op: *op, lhs, rhs },
            IndexExpr::And(a, b) => ScalarNode::And(a, b),
            IndexExpr::Or(a, b) => ScalarNode::Or(a, b),
            IndexExpr::Not(a) => ScalarNode::Not(a),
            IndexExpr::IsNull(a) => ScalarNode::IsNull(a),
            IndexExpr::Like {
                expr,
                pattern,
                negated,
            } => ScalarNode::Like {
                expr,
                pattern,
                negated: *negated,
            },
            IndexExpr::InList {
                expr,
                values,
                negated,
            } => ScalarNode::InList {
                expr,
                values,
                negated: *negated,
            },
            IndexExpr::Case {
                operand,
                branches,
                else_expr,
            } => ScalarNode::Case {
                operand: operand.as_deref(),
                branches,
                else_expr: else_expr.as_deref(),
            },
            IndexExpr::Func {
                op,
                args,
                result_type,
            } => {
                let has_array_arg = *op == rizzdb_core::BuiltinScalarOp::PgArray
                    && args.iter().any(|a| {
                        a.static_data_type(self.col_types)
                            .is_some_and(DataType::is_array)
                    });
                let first_arg_array_elem = if matches!(
                    op,
                    rizzdb_core::BuiltinScalarOp::PgArrayIndex
                        | rizzdb_core::BuiltinScalarOp::ArrayPosition
                ) {
                    args.first()
                        .and_then(|a| a.static_data_type(self.col_types))
                        .and_then(DataType::array_elem)
                } else {
                    None
                };
                ScalarNode::Func {
                    name: op.as_str(),
                    args,
                    result_type: *result_type,
                    has_array_arg,
                    first_arg_array_elem,
                }
            }
            IndexExpr::RowCompare { .. }
            | IndexExpr::RowInList { .. }
            | IndexExpr::SequenceRef(_) => {
                return Err(invalid("expression form not supported in index expression"));
            }
        })
    }
}

/// Evaluates an [`IndexExpr`] over a single table `row` (indexed by `ColumnId::index()`).
///
/// # Errors
///
/// Returns SQL runtime errors (such as division by zero, numeric overflow, invalid cast, or
/// invalid regex) or depth exhaustion.
pub fn eval_index_expr(expr: &IndexExpr, row: &[Value]) -> Result<Value> {
    eval_index_expr_with_types(expr, row, &[])
}

/// Evaluates an [`IndexExpr`] over `row` with static table column types `col_types`.
///
/// # Errors
///
/// Returns SQL runtime errors or depth exhaustion.
pub fn eval_index_expr_with_types(
    expr: &IndexExpr,
    row: &[Value],
    col_types: &[DataType],
) -> Result<Value> {
    let ctx = IndexEvalCtx { row, col_types };
    eval_scalar_tree(&ctx, expr, DepthBudget::new(MAX_INDEX_EXPR_DEPTH + 4))
}

/// Evaluates a partial-index `WHERE` predicate over `row`.
///
/// Returns `Ok(true)` iff the predicate evaluates to `Value::Bool(true)`, `Ok(false)` for
/// `Value::Bool(false)` or `Value::Null`, and an error for any non-boolean value
/// (`docs/internals/indexes-and-segments.md`).
///
/// # Errors
///
/// Propagates evaluation errors or `DatatypeMismatch` if the predicate yields a non-boolean.
pub fn eval_index_predicate(predicate: &IndexExpr, row: &[Value]) -> Result<bool> {
    eval_index_predicate_with_types(predicate, row, &[])
}

/// Evaluates a partial-index `WHERE` predicate over `row` with static table column types.
///
/// # Errors
///
/// Propagates evaluation errors or `DatatypeMismatch` if the predicate yields a non-boolean.
pub fn eval_index_predicate_with_types(
    predicate: &IndexExpr,
    row: &[Value],
    col_types: &[DataType],
) -> Result<bool> {
    expect_bool_condition(
        eval_index_expr_with_types(predicate, row, col_types)?,
        "index predicate",
    )
}

/// Evaluates a partial/expression ordered index's key tuple for `row`
/// (`docs/internals/indexes-and-segments.md`).
///
/// # Errors
///
/// Propagates predicate or key expression evaluation errors.
pub fn eval_index_tuple(
    keys: &[IndexKey],
    predicate: Option<&IndexExpr>,
    row: &[Value],
) -> Result<Option<Vec<Value>>> {
    eval_index_tuple_with_types(keys, predicate, row, &[])
}

/// Evaluates a partial/expression ordered index's key tuple for `row` with static table column
/// types `col_types` (`docs/internals/indexes-and-segments.md`).
///
/// Evaluates `predicate` **before** any key expression: when `predicate` evaluates to `FALSE` or
/// `NULL`, returns `Ok(None)` immediately without evaluating key expressions (preventing
/// division-by-zero or domain errors on excluded rows, matching PostgreSQL `ExecInsertIndexTuples`).
///
/// # Errors
///
/// Propagates predicate or key expression evaluation errors.
pub fn eval_index_tuple_with_types(
    keys: &[IndexKey],
    predicate: Option<&IndexExpr>,
    row: &[Value],
    col_types: &[DataType],
) -> Result<Option<Vec<Value>>> {
    if let Some(pred) = predicate
        && !eval_index_predicate_with_types(pred, row, col_types)?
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
                let mut v = eval_index_expr_with_types(expr, row, col_types)?;
                if v != Value::Null && value_data_type(&v) != Some(*data_type) {
                    v = cast_value(v, &CastTarget::scalar(*data_type), &PURE_RC)?;
                }
                tuple.push(v);
            }
        }
    }
    Ok(Some(tuple))
}

#[cfg(test)]
mod tests {
    use rizzdb_core::ast::CmpOp;
    use rizzdb_core::{
        ArrayElemType, BuiltinScalarOp, ColumnId, IndexArithOp, IndexExpr, IndexKey,
    };

    use super::*;
    use crate::is_scalar;

    #[test]
    fn every_builtin_scalar_op_matches_dispatch() {
        for &op in BuiltinScalarOp::ALL {
            if op.is_eval_scalar() {
                assert!(
                    is_scalar(op.as_str()),
                    "BuiltinScalarOp::{op:?} is_eval_scalar() must agree with is_scalar"
                );
            }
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
        assert_eq!(
            eval_index_tuple(&keys, Some(&pred), &[Value::Int64(0)]).unwrap(),
            None
        );
        assert_eq!(
            eval_index_tuple(&keys, Some(&pred), &[Value::Null]).unwrap(),
            None
        );
        assert_eq!(
            eval_index_tuple(&keys, Some(&pred), &[Value::Int64(4)]).unwrap(),
            Some(vec![Value::Int64(25)])
        );
    }

    #[test]
    fn pure_functions_inlist_and_static_multidim_null_array_parity() {
        let lower_expr = IndexExpr::Func {
            op: BuiltinScalarOp::Lower,
            args: vec![IndexExpr::Column(ColumnId::ZERO)],
            result_type: Some(DataType::Text),
        };
        assert_eq!(
            eval_index_expr(&lower_expr, &[Value::text("Alice@Example.COM")]).unwrap(),
            Value::text("alice@example.com")
        );
        let in_pred = IndexExpr::InList {
            expr: Box::new(IndexExpr::Column(ColumnId::ZERO)),
            values: vec![Value::text("open"), Value::text("pending")],
            negated: false,
        };
        assert!(eval_index_predicate(&in_pred, &[Value::text("open")]).unwrap());
        assert!(!eval_index_predicate(&in_pred, &[Value::text("closed")]).unwrap());
        let coalesce = IndexExpr::Func {
            op: BuiltinScalarOp::Coalesce,
            args: vec![
                IndexExpr::Column(ColumnId::ZERO),
                IndexExpr::Literal(Value::Int64(7)),
            ],
            result_type: Some(DataType::Int64),
        };
        assert_eq!(
            eval_index_expr(&coalesce, &[Value::Null]).unwrap(),
            Value::Int64(7)
        );
        // `ARRAY[null_int_arr_col]` with static column type `INT[]` rejects NULL subarray (`2202E`).
        let multidim_null = IndexExpr::Func {
            op: BuiltinScalarOp::PgArray,
            args: vec![IndexExpr::Column(ColumnId::ZERO)],
            result_type: Some(DataType::Array(ArrayElemType::Int32)),
        };
        let err = eval_index_expr_with_types(
            &multidim_null,
            &[Value::Null],
            &[DataType::Array(ArrayElemType::Int32)],
        )
        .unwrap_err();
        assert!(matches!(
            err,
            rizzdb_core::Error::InvalidQuery { ref message, .. }
                if message.contains("multidimensional arrays")
        ));
    }
}
