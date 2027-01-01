//! Direct evaluator for persisted `CatalogExpr` (`CHECK` constraints and column `DEFAULT`
//! expressions), delegating all scalar algebra to [`crate::expr_eval::eval_scalar_tree`].
//!
//! Because `CHECK` and `DEFAULT` expressions persist as OID- and `ColumnId`-bound binary IR
//! (`CatalogExpr`), runtime evaluation during `INSERT`, `UPDATE`, `COPY FROM STDIN`, and FK
//! `ON DELETE/UPDATE SET DEFAULT` never re-parses SQL strings or depends on mutable enum/column
//! names.

use rizzdb_core::ctx::Resources;
use rizzdb_core::{
    CastTarget, CatalogExpr, ColumnId, DataType, DepthBudget, Error, MAX_CATALOG_EXPR_DEPTH,
    QueryErrorKind, Result, SequenceId, TableDef, Value,
};

use crate::expr_eval::{
    ScalarExprView, ScalarNode, eval_row_compare_tree, eval_row_in_list_tree, eval_scalar_tree,
};
use crate::{invalid, value_data_type};

/// Optional hook evaluating catalog/session functions (`NEXTVAL`, `CURRVAL`, `SETVAL`,
/// `PG_REGCLASS`, `CURRENT_SCHEMA`, etc.) before falling back to [`crate::eval_scalar`].
pub type CatalogFuncHook<'a> = &'a dyn Fn(&str, &[Value]) -> Option<Result<Value>>;

/// Optional hook resolving a bound [`SequenceId`] (`CatalogExpr::SequenceRef`) to its runtime
/// `regclass` OID (`Value::Int64(oid)`).
pub type SequenceRefHook<'a> = &'a dyn Fn(SequenceId) -> Result<Value>;

/// Evaluation context for [`CatalogExpr`] (`CHECK` constraints and column `DEFAULT` expressions).
pub struct CatalogEvalCtx<'a> {
    row: Option<&'a [Value]>,
    col_types: &'a [DataType],
    rc: &'a dyn Resources,
    catalog_funcs: Option<CatalogFuncHook<'a>>,
    sequence_ref: Option<SequenceRefHook<'a>>,
}

impl<'a> CatalogEvalCtx<'a> {
    /// Builds a constant-scope context (for column `DEFAULT` evaluation).
    #[must_use]
    pub fn constant(rc: &'a dyn Resources) -> Self {
        Self {
            row: None,
            col_types: &[],
            rc,
            catalog_funcs: None,
            sequence_ref: None,
        }
    }

    /// Builds a row-scope context (for `CHECK` constraint evaluation).
    #[must_use]
    pub fn for_row(row: &'a [Value], col_types: &'a [DataType], rc: &'a dyn Resources) -> Self {
        Self {
            row: Some(row),
            col_types,
            rc,
            catalog_funcs: None,
            sequence_ref: None,
        }
    }

    /// Attaches a catalog-function hook (for `nextval`, `currval`, `setval`, `current_schema`,
    /// etc.).
    #[must_use]
    pub fn with_catalog_funcs(mut self, hook: Option<CatalogFuncHook<'a>>) -> Self {
        self.catalog_funcs = hook;
        self
    }

    /// Attaches a [`SequenceId`] resolver for [`CatalogExpr::SequenceRef`].
    #[must_use]
    pub fn with_sequence_ref(mut self, hook: Option<SequenceRefHook<'a>>) -> Self {
        self.sequence_ref = hook;
        self
    }
}

impl ScalarExprView<CatalogExpr> for CatalogEvalCtx<'_> {
    fn resources(&self) -> &dyn Resources {
        self.rc
    }

    fn try_catalog_func(&self, name: &str, vals: &[Value]) -> Option<Result<Value>> {
        self.catalog_funcs.and_then(|hook| hook(name, vals))
    }

    fn depth_label(&self) -> &'static str {
        "catalog expression evaluation"
    }

    fn view<'a>(
        &self,
        expr: &'a CatalogExpr,
        budget: DepthBudget,
    ) -> Result<ScalarNode<'a, CatalogExpr>> {
        Ok(match expr {
            CatalogExpr::Column(c) => {
                let row = self.row.ok_or_else(|| {
                    invalid("column reference is not allowed in constant catalog expression")
                })?;
                let v = row.get(c.index()).cloned().ok_or_else(|| {
                    invalid(format!(
                        "catalog expression column slot {} out of bounds (row len {})",
                        c.index(),
                        row.len()
                    ))
                })?;
                ScalarNode::Value(v)
            }
            CatalogExpr::Literal(v) => ScalarNode::Value(v.clone()),
            CatalogExpr::Cast { expr, target } => ScalarNode::Cast {
                expr,
                target,
                is_tz_to_text: expr.static_data_type(self.col_types) == Some(DataType::Timestamptz)
                    && matches!(
                        target,
                        CastTarget::Scalar {
                            data_type: DataType::Text,
                            ..
                        }
                    ),
            },
            CatalogExpr::Neg(inner) => ScalarNode::Neg(inner),
            CatalogExpr::BinOp {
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
            CatalogExpr::Cmp { op, lhs, rhs } => ScalarNode::Cmp { op: *op, lhs, rhs },
            CatalogExpr::And(a, b) => ScalarNode::And(a, b),
            CatalogExpr::Or(a, b) => ScalarNode::Or(a, b),
            CatalogExpr::Not(a) => ScalarNode::Not(a),
            CatalogExpr::IsNull(a) => ScalarNode::IsNull(a),
            CatalogExpr::Like {
                expr,
                pattern,
                negated,
            } => ScalarNode::Like {
                expr,
                pattern,
                negated: *negated,
            },
            CatalogExpr::InList {
                expr,
                values,
                negated,
            } => ScalarNode::InList {
                expr,
                values,
                negated: *negated,
            },
            CatalogExpr::Case {
                operand,
                branches,
                else_expr,
            } => ScalarNode::Case {
                operand: operand.as_deref(),
                branches,
                else_expr: else_expr.as_deref(),
            },
            CatalogExpr::Func {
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
            CatalogExpr::RowCompare { op, lhs, rhs } => {
                ScalarNode::Value(eval_row_compare_tree(self, *op, lhs, rhs, budget)?)
            }
            CatalogExpr::RowInList { lhs, rows, negated } => {
                ScalarNode::Value(eval_row_in_list_tree(self, lhs, rows, *negated, budget)?)
            }
            CatalogExpr::SequenceRef(id) => {
                if let Some(hook) = self.sequence_ref {
                    ScalarNode::Value(hook(*id)?)
                } else if let Some(seq) = self.rc.sequence_def(*id) {
                    let qualified = seq.name.qualified_sql();
                    if let Some(cf) = self.catalog_funcs
                        && let Some(res) = cf("PG_REGCLASS", &[Value::text(&qualified)])
                    {
                        ScalarNode::Value(res?)
                    } else {
                        ScalarNode::Value(Value::text(&qualified))
                    }
                } else {
                    return Err(Error::UnknownTableName {
                        name: format!("sequence#{id}"),
                    });
                }
            }
        })
    }
}

/// Evaluates a [`CatalogExpr`] under `ctx`.
///
/// # Errors
///
/// Returns SQL runtime errors, depth exhaustion, memory budget errors, or cancellation.
pub fn eval_catalog_expr(ctx: &CatalogEvalCtx<'_>, expr: &CatalogExpr) -> Result<Value> {
    eval_scalar_tree(ctx, expr, DepthBudget::new(MAX_CATALOG_EXPR_DEPTH + 4))
}

/// Evaluates a table column's `DEFAULT` expression (or storage fallback), coercing to the column's
/// type and enforcing any persisted `ColumnTypeBound`.
///
/// # Errors
///
/// Returns SQL runtime errors, coercion/type-bound errors, memory budget errors, or cancellation.
pub fn eval_table_default(
    def: &TableDef,
    cid: ColumnId,
    rc: &dyn Resources,
    catalog_funcs: Option<CatalogFuncHook<'_>>,
    sequence_ref: Option<SequenceRefHook<'_>>,
) -> Result<Value> {
    if def.is_dropped(cid) {
        return Ok(Value::Null);
    }
    let dt = def.columns[cid.index()].data_type;
    let raw_val = if let Some(expr) = def.constraints.default_exprs.get(&cid) {
        let ctx = CatalogEvalCtx::constant(rc)
            .with_catalog_funcs(catalog_funcs)
            .with_sequence_ref(sequence_ref);
        let raw = eval_catalog_expr(&ctx, expr)?;
        raw.coerce_for_assignment_with_enums(dt, rc.time_zone(), &|id| rc.enum_def(id))?
    } else {
        def.insert_default_fallback(cid).clone()
    };
    if let Some(&bound) = def.constraints.type_bounds.get(&cid) {
        return bound.enforce_assignment(raw_val);
    }
    Ok(raw_val)
}

/// Validates every persisted `CHECK` constraint of `def` against `row` (indexed by `ColumnId`).
///
/// Uses SQL three-valued logic: `TRUE` and `NULL` pass; `FALSE` returns [`Error::CheckViolation`];
/// any non-boolean value returns `DatatypeMismatch`.
///
/// # Errors
///
/// Returns [`Error::CheckViolation`], `DatatypeMismatch`, SQL runtime errors, or cancellation.
pub fn eval_table_checks(
    def: &TableDef,
    row: &[Value],
    rc: &dyn Resources,
    catalog_funcs: Option<CatalogFuncHook<'_>>,
    sequence_ref: Option<SequenceRefHook<'_>>,
) -> Result<()> {
    if def.constraints.checks.is_empty() {
        return Ok(());
    }
    let col_types: Vec<DataType> = def.columns.iter().map(|c| c.data_type).collect();
    let ctx = CatalogEvalCtx::for_row(row, &col_types, rc)
        .with_catalog_funcs(catalog_funcs)
        .with_sequence_ref(sequence_ref);
    for (idx, chk) in def.constraints.checks.iter().enumerate() {
        let val = eval_catalog_expr(&ctx, &chk.expr)?;
        match val {
            Value::Bool(true) | Value::Null => {}
            Value::Bool(false) => {
                return Err(Error::check_violation(
                    def.name.display_sql(),
                    def.effective_check_name(idx),
                ));
            }
            other => {
                return Err(Error::InvalidQuery {
                    kind: QueryErrorKind::DatatypeMismatch,
                    message: format!(
                        "CHECK constraint must evaluate to boolean, found {:?}",
                        value_data_type(&other)
                    ),
                });
            }
        }
    }
    Ok(())
}
