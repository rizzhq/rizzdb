//! One evaluator of the bound expression IR (ADR-0079): a `TypedExpr` over a row of values,
//! with parameters, memory and cancellation from an [`Env`] (ADR-0080).
//!
//! Delegates all shared scalar expression algebra to [`rizzdb_funcs::eval_scalar_tree`] so
//! query execution and expression-index evaluation (`rizzdb-funcs::index_eval`) share one
//! evaluator without code duplication.

use std::cmp::Ordering;

use rizzdb_core::ast::CmpOp;
use rizzdb_core::ctx::Resources;
use rizzdb_core::{CastTarget, DataType, DepthBudget, Error, Result, Value};
use rizzdb_sql::TypedExpr;

use crate::funcs::{ScalarExprView, ScalarNode, cast_value, eval_scalar_tree};

pub use crate::funcs::expect_bool_condition;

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

/// Casts `v` to `target`, charging what the cast builds to `rc`.
///
/// # Errors
///
/// The cast's SQL error, `MemoryBudgetExceeded` or the cancel reason.
pub fn cast(v: Value, target: &CastTarget, rc: &dyn Resources) -> Result<Value> {
    cast_value(v, target, rc)
}

/// Maximum recursion depth for [`eval_row`] (2x the SQL parser's `Limit::ExprDepth`; left-deep
/// arithmetic chains evaluate iteratively, so every valid parsed query evaluates identically
/// while programmatic deep trees fail cleanly even on 2 MiB debug stacks).
pub const EVAL_MAX_DEPTH: usize = 128;

struct RowEvalCtx<'a> {
    row: &'a [Value],
    outer_rows: &'a [&'a [Value]],
    env: &'a Env<'a>,
}

impl ScalarExprView<TypedExpr> for RowEvalCtx<'_> {
    fn resources(&self) -> &dyn Resources {
        self.env.rc
    }

    fn try_catalog_func(&self, name: &str, vals: &[Value]) -> Option<Result<Value>> {
        self.env.catalog_funcs.and_then(|hook| hook(name, vals))
    }

    fn depth_label(&self) -> &'static str {
        "expression evaluation"
    }

    fn view<'a>(
        &self,
        expr: &'a TypedExpr,
        budget: DepthBudget,
    ) -> Result<ScalarNode<'a, TypedExpr>> {
        Ok(match expr {
            TypedExpr::Column(b) => {
                let src = if b.depth == 0 {
                    self.row
                } else {
                    self.outer_rows
                        .get(usize::from(b.depth - 1))
                        .copied()
                        .ok_or_else(|| {
                            invalid(format!(
                                "correlated outer scope depth {} out of bounds",
                                b.depth
                            ))
                        })?
                };
                let v = src.get(b.slot.0).cloned().ok_or_else(|| {
                    invalid(format!(
                        "bound column slot {} out of bounds (row len {})",
                        b.slot.0,
                        src.len()
                    ))
                })?;
                ScalarNode::Value(v)
            }
            TypedExpr::UnresolvedColumn(c) => {
                return Err(Error::UnknownColumnName {
                    name: c.column.clone(),
                });
            }
            TypedExpr::Literal(v, _) => ScalarNode::Value(v.clone()),
            TypedExpr::Param { index, .. } => {
                let v = self
                    .env
                    .params
                    .get(index.wrapping_sub(1))
                    .cloned()
                    .ok_or_else(|| invalid(format!("no value for parameter ${index}")))?;
                ScalarNode::Value(v)
            }
            TypedExpr::Cast { expr, target } => ScalarNode::Cast {
                expr,
                target,
                is_tz_to_text: expr.describe_data_type() == Some(DataType::Timestamptz)
                    && matches!(
                        target,
                        CastTarget::Scalar {
                            data_type: DataType::Text,
                            ..
                        }
                    ),
            },
            TypedExpr::Neg { expr, .. } => ScalarNode::Neg(expr),
            TypedExpr::BinOp { op, lhs, rhs, ty } => ScalarNode::BinOp {
                op: op.numeric_op(),
                lhs,
                rhs,
                result_type: ty.as_data_type(),
            },
            TypedExpr::Cmp { op, lhs, rhs } => ScalarNode::Cmp { op: *op, lhs, rhs },
            TypedExpr::And(a, b) => ScalarNode::And(a, b),
            TypedExpr::Or(a, b) => ScalarNode::Or(a, b),
            TypedExpr::Not(a) => ScalarNode::Not(a),
            TypedExpr::IsNull(a) => ScalarNode::IsNull(a),
            TypedExpr::Like {
                expr,
                pattern,
                negated,
            } => ScalarNode::Like {
                expr,
                pattern,
                negated: *negated,
            },
            TypedExpr::InSet {
                expr,
                values,
                negated,
            } => {
                let lv = eval_scalar_tree(self, expr, budget)?;
                ScalarNode::Value(values.eval_in_tz(&lv, *negated, self.env.rc.time_zone())?)
            }
            TypedExpr::Case {
                operand,
                branches,
                else_expr,
                ..
            } => ScalarNode::Case {
                operand: operand.as_deref(),
                branches,
                else_expr: else_expr.as_deref(),
            },
            TypedExpr::Func { name, args, ty } => {
                let has_array_arg = name == "PG_ARRAY"
                    && args
                        .iter()
                        .any(|a| a.describe_data_type().is_some_and(DataType::is_array));
                let first_arg_array_elem = if name == "PG_ARRAY_INDEX" || name == "ARRAY_POSITION" {
                    args.first()
                        .and_then(TypedExpr::describe_data_type)
                        .and_then(DataType::array_elem)
                } else {
                    None
                };
                ScalarNode::Func {
                    name,
                    args,
                    result_type: ty.as_data_type(),
                    has_array_arg,
                    first_arg_array_elem,
                }
            }
            TypedExpr::Agg { .. } => {
                return Err(invalid(
                    "unexpected unlowered aggregate in typed expression",
                ));
            }
            TypedExpr::Window { .. } => {
                return Err(invalid(
                    "unexpected unlowered window function in typed expression",
                ));
            }
            TypedExpr::Exists { .. }
            | TypedExpr::InSubquery { .. }
            | TypedExpr::RowInSubquery { .. }
            | TypedExpr::ScalarSubquery { .. }
            | TypedExpr::ArraySubquery { .. } => {
                return Err(invalid(
                    "unmaterialized subquery in typed expression evaluation",
                ));
            }
            TypedExpr::RowCompare { op, lhs, rhs } => {
                ScalarNode::Value(eval_row_compare(self, *op, lhs, rhs, budget)?)
            }
            TypedExpr::RowInList { lhs, rows, negated } => {
                ScalarNode::Value(eval_row_in_list(self, lhs, rows, *negated, budget)?)
            }
            TypedExpr::RowInSet {
                exprs,
                values,
                negated,
            } => {
                let mut vals = Vec::with_capacity(exprs.len());
                for ex in exprs {
                    vals.push(eval_scalar_tree(self, ex, budget)?);
                }
                ScalarNode::Value(values.eval_in_tz(&vals, *negated, self.env.rc.time_zone())?)
            }
            TypedExpr::InitPlan { id, .. } => ScalarNode::Value(self.env.eval_init_scalar(*id)?),
            TypedExpr::InitIn {
                id, expr, negated, ..
            } => {
                let lv = eval_scalar_tree(self, expr, budget)?;
                ScalarNode::Value(self.env.eval_init_in(*id, &lv, *negated)?)
            }
            TypedExpr::InitRowIn {
                id, exprs, negated, ..
            } => {
                let mut vals = Vec::with_capacity(exprs.len());
                for ex in exprs {
                    vals.push(eval_scalar_tree(self, ex, budget)?);
                }
                ScalarNode::Value(self.env.eval_init_row_in(*id, &vals, *negated)?)
            }
        })
    }
}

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
    eval_row_with_budget(expr, row, outer_rows, env, DepthBudget::new(EVAL_MAX_DEPTH))
}

/// Evaluates `expr` over `row` under an explicit recursion [`DepthBudget`].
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
    budget: DepthBudget,
) -> Result<Value> {
    let ctx = RowEvalCtx {
        row,
        outer_rows,
        env,
    };
    eval_scalar_tree(&ctx, expr, budget)
}

#[inline(never)]
fn eval_row_compare(
    ctx: &RowEvalCtx<'_>,
    op: CmpOp,
    lhs: &[TypedExpr],
    rhs: &[TypedExpr],
    budget: DepthBudget,
) -> Result<Value> {
    for (l, r) in lhs.iter().zip(rhs.iter()) {
        let lv = eval_scalar_tree(ctx, l, budget)?;
        let rv = eval_scalar_tree(ctx, r, budget)?;
        if matches!(lv, Value::Json(_)) || matches!(rv, Value::Json(_)) {
            return Err(invalid("Json supports only = and <>"));
        }
        match lv.sql_cmp_mixed_in_tz(&rv, ctx.env.rc.time_zone())? {
            None => return Ok(Value::Null),
            Some(Ordering::Equal) => continue,
            Some(ord) => return Ok(Value::Bool(op.holds(ord))),
        }
    }
    Ok(Value::Bool(op.holds(Ordering::Equal)))
}

#[inline(never)]
fn eval_row_in_list(
    ctx: &RowEvalCtx<'_>,
    lhs: &[TypedExpr],
    rows: &[Vec<TypedExpr>],
    negated: bool,
    budget: DepthBudget,
) -> Result<Value> {
    let mut lhs_vals = Vec::with_capacity(lhs.len());
    for ex in lhs {
        lhs_vals.push(eval_scalar_tree(ctx, ex, budget)?);
    }
    let tz = ctx.env.rc.time_zone();
    let mut list_saw_null = false;
    for rhs_row in rows {
        ctx.env.rc.check_cancel()?;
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
