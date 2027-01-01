//! Vectorized columnar expression compiler and evaluator feeding aggregation
//! and columnar result batches without row-by-row `Vec<Vec<Value>>` materialization.
//!
//! Design notes:
//! - Column references are resolved once at compile time (`ColRef -> usize`), never per row.
//! - Dictionary-compressed text columns (`ColumnVec::Dict`) evaluate `=`, `!=`, `<`, `<=`, `>`,
//!   `>=`, `IN`/`OR` lists, `LIKE`/`NOT LIKE`, and simple `CASE col WHEN <lit> THEN <lit> ...`
//!   once per distinct dictionary code and gather by the `u32` code array.
//! - Searched `CASE` short-circuits fallible branches (`BinOp`/`Neg`) by evaluating them only on
//!   the matching row slice, preserving exact SQL error semantics (division by zero, overflow).
//! - Single-table aggregate and scan queries stream batches via `exec::run_each`, keeping memory
//!   proportional to one scan batch plus aggregate state rather than the full scan output.

use std::cmp::Ordering;
use std::sync::Arc;

use rizzdb_core::{
    Column, ColumnVec, DataType, Dict, Error, F32, F64, PhysicalType, Result, ResultBatch, Value,
};

use rizzdb_core::ast::CmpOp;

use rizzdb_sql::SqlArithOp;

use crate::expr::Env;

mod case;
mod eval;
#[cfg(test)]
mod tests;

pub use case::*;
pub use eval::*;

/// A compiled expression bound to positional column indices of an incoming [`ResultBatch`].
/// Built by [`compile_typed_expr`] and read by [`eval_column`].
#[derive(Clone, Debug, PartialEq)]
pub enum CompiledExpr {
    /// Direct column reference.
    Col {
        /// Positional column index in the input batch.
        idx: usize,
        /// Static column data type.
        dt: DataType,
    },
    /// Scalar literal (typed, may be `Value::Null` when unified with a sibling branch).
    Lit {
        /// Literal value.
        val: Value,
        /// Static expression data type.
        dt: DataType,
    },
    /// Checked `Int64` or `Float64` binary arithmetic.
    BinOp {
        /// Arithmetic operator.
        op: SqlArithOp,
        /// Left operand.
        lhs: Box<CompiledExpr>,
        /// Right operand.
        rhs: Box<CompiledExpr>,
        /// Result data type.
        dt: DataType,
    },
    /// Unary negation on `Int64` or `Float64`.
    Neg {
        /// Operand expression.
        expr: Box<CompiledExpr>,
        /// Result data type.
        dt: DataType,
    },
    /// Typed comparison producing `Bool`.
    Cmp {
        /// Comparison operator.
        op: CmpOp,
        /// Left operand.
        lhs: Box<CompiledExpr>,
        /// Right operand.
        rhs: Box<CompiledExpr>,
    },
    /// `col = lit1 OR col = lit2 ...` (from `IN (...)` or explicit `OR` chains) on a `Text` column.
    InTextLits {
        /// Target column index.
        col: usize,
        /// Constant text literals to match against.
        lits: Vec<Arc<str>>,
    },
    /// `col = lit1 OR col = lit2 ...` on an integer (`Int16`/`Int32`/`Int64`) column (sorted, deduplicated).
    InIntLits {
        /// Target column index.
        col: usize,
        /// Sorted, deduplicated integer literals to match against.
        lits: Vec<i64>,
    },
    /// Three-valued SQL `AND`.
    And(Box<CompiledExpr>, Box<CompiledExpr>),
    /// Three-valued SQL `OR`.
    Or(Box<CompiledExpr>, Box<CompiledExpr>),
    /// Three-valued SQL `NOT`.
    Not(Box<CompiledExpr>),
    /// `expr IS NULL` (always non-null `Bool`).
    IsNull(Box<CompiledExpr>),
    /// `LIKE` / `NOT LIKE` with a constant non-null pattern on a `Text` expression.
    LikeConst {
        /// Input text expression.
        expr: Box<CompiledExpr>,
        /// Constant `LIKE` pattern.
        pattern: Arc<str>,
        /// `true` for `NOT LIKE`.
        negated: bool,
    },
    /// `CASE col WHEN 'a' THEN 0 WHEN 'b' THEN 1 ... ELSE <opt> END` over a `Text` column.
    CaseTextToIntLut {
        /// Target text column index.
        col: usize,
        /// `(pattern, output)` lookup entries.
        entries: Vec<(Arc<str>, i64)>,
        /// Optional `ELSE` fallback value.
        else_val: Option<i64>,
    },
    /// `CASE WHEN int_col < k0 THEN v0 WHEN int_col < k1 THEN v1 ... [ELSE ve] END` (and `<=`)
    /// with strictly ascending thresholds `k0 < k1 < ...`, evaluated via binary search in one pass
    /// without intermediate batch gathers.
    CaseIntBands {
        /// Target integer column index.
        col: usize,
        /// Ascending `(threshold, inclusive, output)` band definitions.
        bands: Vec<(i64, bool, i64)>,
        /// Optional `ELSE` fallback value.
        else_val: Option<i64>,
    },
    /// Searched `CASE WHEN cond_i THEN then_i ... [ELSE else_expr] END`.
    CaseCond {
        /// `(condition, result)` branches in evaluation order.
        branches: Vec<(CompiledExpr, CompiledExpr)>,
        /// Optional `ELSE` expression.
        else_expr: Option<Box<CompiledExpr>>,
        /// Unified result data type.
        dt: DataType,
    },
    /// Simple `CASE operand WHEN w_i THEN t_i ... [ELSE else_expr] END`.
    CaseSimple {
        /// Operand evaluated once and compared to each `WHEN` expression.
        operand: Box<CompiledExpr>,
        /// `(when, then)` branches in evaluation order.
        branches: Vec<(CompiledExpr, CompiledExpr)>,
        /// Optional `ELSE` expression.
        else_expr: Option<Box<CompiledExpr>>,
        /// Unified result data type.
        dt: DataType,
    },
    /// `CAST(expr AS DOUBLE PRECISION)` of an `Int64` expression.
    IntToFloat(Box<CompiledExpr>),
    /// Lazily evaluated uncorrelated subquery slot (`Scalar`, `EXISTS`, `ARRAY`) read from
    /// `Env`'s `InitPlanArena` on non-empty batches only (`may_error() == true`).
    InitPlan {
        /// Slot index in the active `InitPlanArena`.
        id: rizzdb_sql::InitPlanId,
        /// Static expression data type.
        dt: DataType,
    },
    /// A bound expression no vector kernel covers, evaluated row by row inside the batch
    /// (`eval_typed_expr`) and collected into a column of its static type.
    Row {
        /// Bound scalar expression evaluated row by row.
        expr: Box<rizzdb_sql::TypedExpr>,
        /// Static result data type.
        dt: DataType,
    },
}

impl CompiledExpr {
    /// Whether the expression is evaluated row by row (no columnar form).
    #[must_use]
    pub fn is_row(&self) -> bool {
        matches!(self, Self::Row { .. })
    }

    /// The type of the column it evaluates to.
    #[must_use]
    pub fn data_type(&self) -> DataType {
        match self {
            Self::Col { dt, .. }
            | Self::Lit { dt, .. }
            | Self::BinOp { dt, .. }
            | Self::Neg { dt, .. }
            | Self::CaseCond { dt, .. }
            | Self::CaseSimple { dt, .. }
            | Self::InitPlan { dt, .. }
            | Self::Row { dt, .. } => *dt,
            Self::CaseTextToIntLut { .. } | Self::CaseIntBands { .. } => DataType::Int64,
            Self::IntToFloat(_) => DataType::Float64,
            Self::Cmp { .. }
            | Self::InTextLits { .. }
            | Self::InIntLits { .. }
            | Self::And(..)
            | Self::Or(..)
            | Self::Not(_)
            | Self::IsNull(_)
            | Self::LikeConst { .. } => DataType::Bool,
        }
    }

    /// Returns `true` if evaluating this expression on a row can produce a runtime error
    /// (arithmetic overflow, division by zero, or lazy `InitPlan` evaluation) and therefore must
    /// be short-circuited in `CASE`.
    pub(super) fn may_error(&self) -> bool {
        let mut stack = vec![self];
        while let Some(cur) = stack.pop() {
            match cur {
                Self::BinOp { .. }
                | Self::Neg { .. }
                | Self::InitPlan { .. }
                | Self::Row { .. } => return true,
                Self::Col { .. }
                | Self::Lit { .. }
                | Self::InTextLits { .. }
                | Self::InIntLits { .. }
                | Self::CaseTextToIntLut { .. }
                | Self::CaseIntBands { .. } => {}
                Self::Cmp { lhs, rhs, .. } | Self::And(lhs, rhs) | Self::Or(lhs, rhs) => {
                    stack.push(lhs);
                    stack.push(rhs);
                }
                Self::Not(e)
                | Self::IsNull(e)
                | Self::IntToFloat(e)
                | Self::LikeConst { expr: e, .. } => stack.push(e),
                Self::CaseCond {
                    branches,
                    else_expr,
                    ..
                } => {
                    for (w, t) in branches {
                        stack.push(w);
                        stack.push(t);
                    }
                    if let Some(e) = else_expr {
                        stack.push(e);
                    }
                }
                Self::CaseSimple {
                    operand,
                    branches,
                    else_expr,
                    ..
                } => {
                    stack.push(operand);
                    for (w, t) in branches {
                        stack.push(w);
                        stack.push(t);
                    }
                    if let Some(e) = else_expr {
                        stack.push(e);
                    }
                }
            }
        }
        false
    }
}

/// Drops `CompiledExpr` trees iteratively using an explicit heap stack so dropping deeply nested
/// trees never overflows the thread stack.
impl Drop for CompiledExpr {
    fn drop(&mut self) {
        fn push_children(node: &mut CompiledExpr, stack: &mut Vec<CompiledExpr>) {
            let take = |slot: &mut CompiledExpr| {
                std::mem::replace(
                    slot,
                    CompiledExpr::Lit {
                        val: Value::Null,
                        dt: DataType::Bool,
                    },
                )
            };
            match node {
                CompiledExpr::Col { .. }
                | CompiledExpr::Lit { .. }
                | CompiledExpr::InTextLits { .. }
                | CompiledExpr::InIntLits { .. }
                | CompiledExpr::CaseTextToIntLut { .. }
                | CompiledExpr::CaseIntBands { .. }
                | CompiledExpr::InitPlan { .. }
                | CompiledExpr::Row { .. } => {}
                CompiledExpr::BinOp { lhs, rhs, .. }
                | CompiledExpr::Cmp { lhs, rhs, .. }
                | CompiledExpr::And(lhs, rhs)
                | CompiledExpr::Or(lhs, rhs) => {
                    stack.push(take(lhs));
                    stack.push(take(rhs));
                }
                CompiledExpr::Neg { expr, .. }
                | CompiledExpr::Not(expr)
                | CompiledExpr::IsNull(expr)
                | CompiledExpr::LikeConst { expr, .. }
                | CompiledExpr::IntToFloat(expr) => {
                    stack.push(take(expr));
                }
                CompiledExpr::CaseCond {
                    branches,
                    else_expr,
                    ..
                } => {
                    for (w, t) in std::mem::take(branches) {
                        stack.push(w);
                        stack.push(t);
                    }
                    if let Some(e) = else_expr.take() {
                        stack.push(*e);
                    }
                }
                CompiledExpr::CaseSimple {
                    operand,
                    branches,
                    else_expr,
                    ..
                } => {
                    stack.push(take(operand));
                    for (w, t) in std::mem::take(branches) {
                        stack.push(w);
                        stack.push(t);
                    }
                    if let Some(e) = else_expr.take() {
                        stack.push(*e);
                    }
                }
            }
        }
        let mut stack = Vec::new();
        push_children(self, &mut stack);
        while let Some(mut cur) = stack.pop() {
            push_children(&mut cur, &mut stack);
        }
    }
}

/// Attempts to recognize an `OR`-chain of equalities on the same column against non-null literals
/// (the shape produced by `col IN ('a', 'b', ...)`).
pub(super) fn try_compile_in_or_chain(expr: &rizzdb_sql::TypedExpr) -> Option<CompiledExpr> {
    use rizzdb_sql::TypedExpr;
    let mut parts = Vec::new();
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        match cur {
            TypedExpr::Or(a, b) => {
                stack.push(b);
                stack.push(a);
            }
            other => parts.push(other),
        }
    }
    if parts.len() < 2 {
        return None;
    }
    let mut target_col: Option<(usize, DataType)> = None;
    let mut text_lits: Vec<Arc<str>> = Vec::new();
    let mut int_lits: Vec<i64> = Vec::new();
    for part in parts {
        let TypedExpr::Cmp {
            op: CmpOp::Eq,
            lhs,
            rhs,
        } = part
        else {
            return None;
        };
        let (binding, lit_val) = match (lhs.as_ref(), rhs.as_ref()) {
            (TypedExpr::Column(b), TypedExpr::Literal(v, _))
            | (TypedExpr::Literal(v, _), TypedExpr::Column(b))
                if b.depth == 0 =>
            {
                (*b, v)
            }
            _ => return None,
        };
        let idx = binding.slot.0;
        let dt = binding.data_type;
        match target_col {
            None => target_col = Some((idx, dt)),
            Some((prev_idx, _)) if prev_idx == idx => {}
            _ => return None,
        }
        match (dt, lit_val) {
            (DataType::Text, Value::Text(s)) => text_lits.push(Arc::clone(s)),
            (DataType::Int16 | DataType::Int32 | DataType::Int64, v) if v.as_i64().is_some() => {
                int_lits.push(v.as_i64().expect("checked integer"));
            }
            _ => return None,
        }
    }
    let (col, dt) = target_col?;
    match dt {
        DataType::Text => Some(CompiledExpr::InTextLits {
            col,
            lits: text_lits,
        }),
        DataType::Int16 | DataType::Int32 | DataType::Int64 => {
            int_lits.sort_unstable();
            int_lits.dedup();
            int_lits.shrink_to_fit();
            Some(CompiledExpr::InIntLits {
                col,
                lits: int_lits,
            })
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompileSkip {
    /// Subtree is an untyped `NULL` expression whose type can be supplied by a sibling hint.
    NeedsNullHint,
    /// Subtree uses an operation unsupported by the vectorized evaluator; retrying with a hint
    /// cannot succeed.
    Unsupported,
}

/// Compiles an already-bound and type-coerced [`rizzdb_sql::TypedExpr`] directly using integer
/// [`rizzdb_sql::SlotId`] coordinates (zero string column lookups).
pub fn compile_typed_expr(expr: &rizzdb_sql::TypedExpr) -> Option<CompiledExpr> {
    let budget = rizzdb_core::DepthBudget::new(crate::expr::EVAL_MAX_DEPTH);
    compile_typed_expr_hint(expr, None, budget)
        .ok()
        .or_else(|| row_compiled_with_hint(expr, None))
}

/// Single-authority compiler for boolean filter predicates (`WHERE`, `HAVING`, `JOIN ON`).
///
/// Passes `Some(DataType::Bool)` as the untyped-`NULL` hint so expressions with `ExprType::Unknown`
/// (such as `WHERE NULL`, `WHERE COALESCE(NULL, NULL)`, `HAVING NULL`, or `CASE ... THEN NULL`)
/// compile directly to `ColumnVec::Bool` instead of defaulting to `Int64`.
pub fn compile_typed_filter(expr: &rizzdb_sql::TypedExpr) -> Option<CompiledExpr> {
    let budget = rizzdb_core::DepthBudget::new(crate::expr::EVAL_MAX_DEPTH);
    compile_typed_expr_hint(expr, Some(DataType::Bool), budget)
        .ok()
        .or_else(|| row_compiled_with_hint(expr, Some(DataType::Bool)))
}

/// The per-row form of `expr`, for a bound expression over the batch's own columns only.
fn row_compiled_with_hint(
    expr: &rizzdb_sql::TypedExpr,
    null_hint: Option<DataType>,
) -> Option<CompiledExpr> {
    if !row_evaluable(expr) {
        return None;
    }
    Some(CompiledExpr::Row {
        dt: expr
            .describe_data_type()
            .or(null_hint)
            .unwrap_or(DataType::Int64),
        expr: Box::new(expr.clone()),
    })
}

/// Whether `eval_typed_expr` can evaluate `expr` from one batch row: no outer reference,
/// aggregate, parameter, unresolved name or unmaterialized subquery, and within a safe clone
/// depth (`512`, above `Limit::TreeDepth = 257` so legal arithmetic/concat chains still compile
/// to `CompiledExpr::Row` while programmatic 10k-deep trees cannot overflow `Clone`).
pub(super) fn row_evaluable(expr: &rizzdb_sql::TypedExpr) -> bool {
    const MAX_ROW_CLONE_DEPTH: usize = 512;
    use rizzdb_sql::TypedExpr;
    let mut stack = vec![(expr, 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        if depth >= MAX_ROW_CLONE_DEPTH {
            return false;
        }
        let next = depth + 1;
        match cur {
            TypedExpr::Column(b) => {
                if b.depth != 0 {
                    return false;
                }
            }
            TypedExpr::Literal(..) => {}
            TypedExpr::UnresolvedColumn(_)
            | TypedExpr::Param { .. }
            | TypedExpr::Agg { .. }
            | TypedExpr::Window { .. }
            | TypedExpr::Exists { .. }
            | TypedExpr::InSubquery { .. }
            | TypedExpr::RowInSubquery { .. }
            | TypedExpr::ScalarSubquery { .. }
            | TypedExpr::ArraySubquery { .. } => return false,
            TypedExpr::InitPlan { .. } => {}
            TypedExpr::Cast { expr, .. }
            | TypedExpr::Neg { expr, .. }
            | TypedExpr::Not(expr)
            | TypedExpr::IsNull(expr)
            | TypedExpr::InSet { expr, .. }
            | TypedExpr::InitIn { expr, .. } => stack.push((expr, next)),
            TypedExpr::BinOp { lhs, rhs, .. }
            | TypedExpr::Cmp { lhs, rhs, .. }
            | TypedExpr::Like {
                expr: lhs,
                pattern: rhs,
                ..
            } => {
                stack.push((lhs, next));
                stack.push((rhs, next));
            }
            TypedExpr::And(a, b) | TypedExpr::Or(a, b) => {
                stack.push((a, next));
                stack.push((b, next));
            }
            TypedExpr::Case {
                operand,
                branches,
                else_expr,
                ..
            } => {
                if let Some(op) = operand {
                    stack.push((op, next));
                }
                for (w, t) in branches {
                    stack.push((w, next));
                    stack.push((t, next));
                }
                if let Some(el) = else_expr {
                    stack.push((el, next));
                }
            }
            TypedExpr::Func { args, .. }
            | TypedExpr::RowInSet { exprs: args, .. }
            | TypedExpr::InitRowIn { exprs: args, .. } => {
                for a in args {
                    stack.push((a, next));
                }
            }
            TypedExpr::RowCompare { lhs, rhs, .. } => {
                for l in lhs {
                    stack.push((l, next));
                }
                for r in rhs {
                    stack.push((r, next));
                }
            }
            TypedExpr::RowInList { lhs, rows, .. } => {
                for l in lhs {
                    stack.push((l, next));
                }
                for row in rows {
                    for r in row {
                        stack.push((r, next));
                    }
                }
            }
        }
    }
    true
}

/// Evaluates `expr` on each row of `batch` into a column of its bound type `dt` (types are
/// final after bind, ADR-0079): a value of another type is converted to `dt`.
pub(super) fn eval_row_column(
    expr: &rizzdb_sql::TypedExpr,
    dt: DataType,
    batch: &ResultBatch,
    env: &Env<'_>,
) -> Result<Column> {
    let n = batch.len();
    let cols = batch.columns();
    let mut row: Vec<Value> = Vec::with_capacity(cols.len());
    let mut out = Column::with_capacity(dt, n);
    // Each value is charged as it is made, so one batch of large values (`repeat`, `||`) fails
    // at the pool limit instead of after the column is built.
    let mut guard = rizzdb_core::ctx::Reservation::new(env.rc);
    let metered = env.rc.metered();
    for i in 0..n {
        if i & 255 == 0 {
            env.rc.check_cancel()?;
        }
        row.clear();
        row.extend(cols.iter().map(|c| c.get(i)));
        let mut v = crate::expr::eval_row(expr, &row, &[], env)?;
        if v != Value::Null && !dt.admits(&v) {
            v = v.coerce_to_type(dt)?;
        }
        if metered {
            guard.grow(rizzdb_core::query_memory::value_bytes(&v))?;
        }
        out.try_push(&v).map_err(|e| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: e.to_string(),
        })?;
    }
    Ok(out)
}

pub(super) fn is_vec_scalar_dt(dt: DataType) -> bool {
    matches!(
        dt,
        DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Float32
            | DataType::Float64
            | DataType::Bool
            | DataType::Text
            | DataType::Bytes
            | DataType::Json
    )
}

pub(super) fn compile_typed_expr_hint(
    expr: &rizzdb_sql::TypedExpr,
    null_hint: Option<DataType>,
    budget: rizzdb_core::DepthBudget,
) -> std::result::Result<CompiledExpr, CompileSkip> {
    use rizzdb_sql::TypedExpr;
    let budget = budget.try_enter().ok_or(CompileSkip::Unsupported)?;
    match expr {
        TypedExpr::Column(b) if b.depth == 0 => Ok(CompiledExpr::Col {
            idx: b.slot.0,
            dt: b.data_type,
        }),
        TypedExpr::Literal(Value::Null, _) => Ok(CompiledExpr::Lit {
            val: Value::Null,
            dt: null_hint.ok_or(CompileSkip::NeedsNullHint)?,
        }),
        TypedExpr::Literal(v, ty) => {
            let dt = ty.as_data_type().ok_or(CompileSkip::Unsupported)?;
            if !is_vec_scalar_dt(dt) {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::Lit { val: v.clone(), dt })
        }
        TypedExpr::BinOp {
            op, lhs: a, rhs: b, ..
        } => {
            let lhs = compile_typed_expr_hint(a, null_hint, budget);
            let rhs = match &lhs {
                Ok(l) => compile_typed_expr_hint(b, Some(l.data_type()), budget),
                Err(CompileSkip::NeedsNullHint) => compile_typed_expr_hint(b, null_hint, budget),
                Err(CompileSkip::Unsupported) => return Err(CompileSkip::Unsupported),
            };
            let (lhs, rhs) = match (lhs, rhs) {
                (Ok(l), Ok(r)) => (l, r),
                (Err(CompileSkip::NeedsNullHint), Ok(r)) => {
                    let l = compile_typed_expr_hint(a, Some(r.data_type()), budget)?;
                    (l, r)
                }
                (Err(CompileSkip::NeedsNullHint), Err(CompileSkip::NeedsNullHint)) => {
                    return Err(CompileSkip::NeedsNullHint);
                }
                _ => return Err(CompileSkip::Unsupported),
            };
            // `Int64` with `Float64` computes in `Float64` (the numeric promotion).
            let widen = |e: CompiledExpr| match e.data_type() {
                DataType::Int64 => CompiledExpr::IntToFloat(Box::new(e)),
                _ => e,
            };
            let (lhs, rhs) = match (lhs.data_type(), rhs.data_type()) {
                (DataType::Int64, DataType::Float64) | (DataType::Float64, DataType::Int64) => {
                    (widen(lhs), widen(rhs))
                }
                _ => (lhs, rhs),
            };
            let dt = lhs.data_type();
            if dt != rhs.data_type()
                || !matches!(
                    dt,
                    DataType::Int16
                        | DataType::Int32
                        | DataType::Int64
                        | DataType::Float32
                        | DataType::Float64
                )
            {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::BinOp {
                op: *op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                dt,
            })
        }
        TypedExpr::Cast {
            expr: a,
            target:
                rizzdb_core::CastTarget::Scalar {
                    data_type: DataType::Float64,
                    bound: None,
                },
        } => {
            let inner = compile_typed_expr_hint(a, Some(DataType::Int64), budget)?;
            if inner.data_type() != DataType::Int64 {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::IntToFloat(Box::new(inner)))
        }
        TypedExpr::Neg { expr: a, .. } => {
            let inner = compile_typed_expr_hint(a, null_hint, budget)?;
            let dt = inner.data_type();
            if !matches!(
                dt,
                DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::Float32
                    | DataType::Float64
            ) {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::Neg {
                expr: Box::new(inner),
                dt,
            })
        }
        TypedExpr::Cmp { op, lhs: a, rhs: b } => {
            let lhs = compile_typed_expr_hint(a, None, budget);
            let rhs = match &lhs {
                Ok(l) => compile_typed_expr_hint(b, Some(l.data_type()), budget),
                Err(CompileSkip::NeedsNullHint) => compile_typed_expr_hint(b, None, budget),
                Err(CompileSkip::Unsupported) => return Err(CompileSkip::Unsupported),
            };
            let (lhs, rhs) = match (lhs, rhs) {
                (Ok(l), Ok(r)) => (l, r),
                (Err(CompileSkip::NeedsNullHint), Ok(r)) => {
                    let l = compile_typed_expr_hint(a, Some(r.data_type()), budget)?;
                    (l, r)
                }
                (Err(CompileSkip::NeedsNullHint), Err(CompileSkip::NeedsNullHint)) => {
                    return Err(CompileSkip::Unsupported);
                }
                _ => return Err(CompileSkip::Unsupported),
            };
            let ldt = lhs.data_type();
            let rdt = rhs.data_type();
            if ldt != rdt
                || !matches!(
                    ldt,
                    DataType::Int16
                        | DataType::Int32
                        | DataType::Int64
                        | DataType::Float32
                        | DataType::Float64
                        | DataType::Bool
                        | DataType::Text
                        | DataType::Bytes
                )
            {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::Cmp {
                op: *op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            })
        }
        TypedExpr::And(a, b) => {
            let lhs = compile_typed_expr_hint(a, Some(DataType::Bool), budget)?;
            let rhs = compile_typed_expr_hint(b, Some(DataType::Bool), budget)?;
            if lhs.data_type() != DataType::Bool || rhs.data_type() != DataType::Bool {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::And(Box::new(lhs), Box::new(rhs)))
        }
        TypedExpr::Or(a, b) => {
            if let Some(in_chain) = try_compile_in_or_chain(expr) {
                return Ok(in_chain);
            }
            let lhs = compile_typed_expr_hint(a, Some(DataType::Bool), budget)?;
            let rhs = compile_typed_expr_hint(b, Some(DataType::Bool), budget)?;
            if lhs.data_type() != DataType::Bool || rhs.data_type() != DataType::Bool {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::Or(Box::new(lhs), Box::new(rhs)))
        }
        TypedExpr::Not(a) => {
            let inner = compile_typed_expr_hint(a, Some(DataType::Bool), budget)?;
            if inner.data_type() != DataType::Bool {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::Not(Box::new(inner)))
        }
        TypedExpr::IsNull(a) => {
            let inner = compile_typed_expr_hint(a, Some(DataType::Int64), budget)?;
            Ok(CompiledExpr::IsNull(Box::new(inner)))
        }
        TypedExpr::Like {
            expr: subj,
            pattern,
            negated,
        } => {
            let TypedExpr::Literal(Value::Text(pat), _) = pattern.as_ref() else {
                return Err(CompileSkip::Unsupported);
            };
            let inner = compile_typed_expr_hint(subj, Some(DataType::Text), budget)?;
            if inner.data_type() != DataType::Text {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::LikeConst {
                expr: Box::new(inner),
                pattern: Arc::clone(pat),
                negated: *negated,
            })
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => compile_typed_case(
            operand.as_deref(),
            branches,
            else_expr.as_deref(),
            null_hint,
            budget,
        ),
        TypedExpr::InitPlan { id, ty } => {
            let dt = ty
                .as_data_type()
                .or(null_hint)
                .ok_or(CompileSkip::NeedsNullHint)?;
            Ok(CompiledExpr::InitPlan { id: *id, dt })
        }
        TypedExpr::Column(_)
        | TypedExpr::UnresolvedColumn(_)
        | TypedExpr::Func { .. }
        | TypedExpr::Cast { .. }
        | TypedExpr::Agg { .. }
        | TypedExpr::Window { .. }
        | TypedExpr::Param { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::InSet { .. }
        | TypedExpr::RowCompare { .. }
        | TypedExpr::RowInList { .. }
        | TypedExpr::RowInSubquery { .. }
        | TypedExpr::RowInSet { .. }
        | TypedExpr::InitIn { .. }
        | TypedExpr::InitRowIn { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => Err(CompileSkip::Unsupported),
    }
}

pub(super) fn compile_typed_case(
    operand: Option<&rizzdb_sql::TypedExpr>,
    branches: &[(rizzdb_sql::TypedExpr, rizzdb_sql::TypedExpr)],
    else_expr: Option<&rizzdb_sql::TypedExpr>,
    null_hint: Option<DataType>,
    budget: rizzdb_core::DepthBudget,
) -> std::result::Result<CompiledExpr, CompileSkip> {
    use rizzdb_sql::TypedExpr;
    if branches.is_empty() {
        return match else_expr {
            Some(e) => compile_typed_expr_hint(e, null_hint, budget),
            None => Ok(CompiledExpr::Lit {
                val: Value::Null,
                dt: null_hint.ok_or(CompileSkip::NeedsNullHint)?,
            }),
        };
    }

    // Fast specialization: `CASE text_col WHEN 'lit1' THEN int1 ... [ELSE int_or_null] END`.
    if let Some(TypedExpr::Column(b)) = operand
        && b.depth == 0
        && b.data_type == DataType::Text
    {
        let col = b.slot.0;
        let mut entries = Vec::with_capacity(branches.len());
        let mut all_lit = true;
        for (w, t) in branches {
            match (w, t) {
                (
                    TypedExpr::Literal(Value::Text(ws), _),
                    TypedExpr::Literal(Value::Int64(tv), _),
                ) => {
                    entries.push((Arc::clone(ws), *tv));
                }
                _ => {
                    all_lit = false;
                    break;
                }
            }
        }
        if all_lit {
            let else_ok = match else_expr {
                None | Some(TypedExpr::Literal(Value::Null, _)) => Some(None),
                Some(TypedExpr::Literal(Value::Int64(v), _)) => Some(Some(*v)),
                _ => None,
            };
            if let Some(else_val) = else_ok {
                return Ok(CompiledExpr::CaseTextToIntLut {
                    col,
                    entries,
                    else_val,
                });
            }
        }
    }

    // Fast specialization: `CASE WHEN int_col < k0 THEN v0 WHEN int_col < k1 THEN v1 ... [ELSE ve] END`
    // (also supports `<=` and `lit > int_col` / `lit >= int_col`) with strictly ascending `k_i`.
    if operand.is_none() && branches.len() >= 2 {
        let mut target_col: Option<usize> = None;
        let mut bands: Vec<(i64, bool, i64)> = Vec::with_capacity(branches.len());
        let mut ok = true;
        for (w, t) in branches {
            let TypedExpr::Literal(Value::Int64(res_v), _) = t else {
                ok = false;
                break;
            };
            let TypedExpr::Cmp { op, lhs: a, rhs: b } = w else {
                ok = false;
                break;
            };
            let parsed = match (op, a.as_ref(), b.as_ref()) {
                (CmpOp::Lt, TypedExpr::Column(cb), TypedExpr::Literal(Value::Int64(k), _)) => {
                    Some((*cb, *k, false))
                }
                (CmpOp::Le, TypedExpr::Column(cb), TypedExpr::Literal(Value::Int64(k), _)) => {
                    Some((*cb, *k, true))
                }
                (CmpOp::Gt, TypedExpr::Literal(Value::Int64(k), _), TypedExpr::Column(cb)) => {
                    Some((*cb, *k, false))
                }
                (CmpOp::Ge, TypedExpr::Literal(Value::Int64(k), _), TypedExpr::Column(cb)) => {
                    Some((*cb, *k, true))
                }
                _ => None,
            };
            let Some((cb, k, inc)) = parsed else {
                ok = false;
                break;
            };
            if cb.depth != 0 || cb.data_type != DataType::Int64 {
                ok = false;
                break;
            }
            let col = cb.slot.0;
            match target_col {
                None => target_col = Some(col),
                Some(prev) if prev == col => {}
                _ => {
                    ok = false;
                    break;
                }
            }
            if let Some(&(prev_k, _, _)) = bands.last()
                && k <= prev_k
            {
                ok = false;
                break;
            }
            bands.push((k, inc, *res_v));
        }
        if ok && let Some(col) = target_col {
            let else_ok = match else_expr {
                None | Some(TypedExpr::Literal(Value::Null, _)) => Some(None),
                Some(TypedExpr::Literal(Value::Int64(v), _)) => Some(Some(*v)),
                _ => None,
            };
            if let Some(else_val) = else_ok {
                return Ok(CompiledExpr::CaseIntBands {
                    col,
                    bands,
                    else_val,
                });
            }
        }
    }

    // Compile THEN and ELSE expressions in one pass, keeping already-compiled branches and only
    // deferring `NeedsNullHint` slots until the common result type is known.
    let mut res_dt: Option<DataType> = null_hint;
    let mut pre_thens: Vec<Option<CompiledExpr>> = Vec::with_capacity(branches.len());
    for (_, t) in branches {
        match compile_typed_expr_hint(t, res_dt, budget) {
            Ok(ct) => {
                let dt = ct.data_type();
                match res_dt {
                    None => res_dt = Some(dt),
                    Some(prev) if prev == dt => {}
                    _ => return Err(CompileSkip::Unsupported),
                }
                pre_thens.push(Some(ct));
            }
            Err(CompileSkip::NeedsNullHint) => pre_thens.push(None),
            Err(CompileSkip::Unsupported) => return Err(CompileSkip::Unsupported),
        }
    }
    let pre_else = match else_expr {
        Some(e) => match compile_typed_expr_hint(e, res_dt, budget) {
            Ok(ce) => {
                let dt = ce.data_type();
                match res_dt {
                    None => res_dt = Some(dt),
                    Some(prev) if prev == dt => {}
                    _ => return Err(CompileSkip::Unsupported),
                }
                Some(Some(ce))
            }
            Err(CompileSkip::NeedsNullHint) => Some(None),
            Err(CompileSkip::Unsupported) => return Err(CompileSkip::Unsupported),
        },
        None => None,
    };
    let dt = res_dt.ok_or(CompileSkip::NeedsNullHint)?;
    if !matches!(
        dt,
        DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Float32
            | DataType::Float64
            | DataType::Bool
            | DataType::Text
            | DataType::Bytes
    ) {
        return Err(CompileSkip::Unsupported);
    }

    let compiled_else = match (else_expr, pre_else) {
        (Some(_), Some(Some(ce))) => Some(Box::new(ce)),
        (Some(e), Some(None)) => {
            let ce = compile_typed_expr_hint(e, Some(dt), budget)?;
            if ce.data_type() != dt {
                return Err(CompileSkip::Unsupported);
            }
            Some(Box::new(ce))
        }
        _ => None,
    };

    match operand {
        None => {
            let mut compiled_branches = Vec::with_capacity(branches.len());
            for ((w, t), pre) in branches.iter().zip(pre_thens) {
                let cw = compile_typed_expr_hint(w, Some(DataType::Bool), budget)?;
                if cw.data_type() != DataType::Bool {
                    return Err(CompileSkip::Unsupported);
                }
                let ct = match pre {
                    Some(ct) => ct,
                    None => {
                        let ct = compile_typed_expr_hint(t, Some(dt), budget)?;
                        if ct.data_type() != dt {
                            return Err(CompileSkip::Unsupported);
                        }
                        ct
                    }
                };
                compiled_branches.push((cw, ct));
            }
            Ok(CompiledExpr::CaseCond {
                branches: compiled_branches,
                else_expr: compiled_else,
                dt,
            })
        }
        Some(op) => {
            let cop = compile_typed_expr_hint(op, None, budget)?;
            let op_dt = cop.data_type();
            if !matches!(
                op_dt,
                DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::Float32
                    | DataType::Float64
                    | DataType::Bool
                    | DataType::Text
                    | DataType::Bytes
            ) {
                return Err(CompileSkip::Unsupported);
            }
            let mut compiled_branches = Vec::with_capacity(branches.len());
            for ((w, t), pre) in branches.iter().zip(pre_thens) {
                let cw = compile_typed_expr_hint(w, Some(op_dt), budget)?;
                if cw.data_type() != op_dt {
                    return Err(CompileSkip::Unsupported);
                }
                let ct = match pre {
                    Some(ct) => ct,
                    None => {
                        let ct = compile_typed_expr_hint(t, Some(dt), budget)?;
                        if ct.data_type() != dt {
                            return Err(CompileSkip::Unsupported);
                        }
                        ct
                    }
                };
                compiled_branches.push((cw, ct));
            }
            Ok(CompiledExpr::CaseSimple {
                operand: Box::new(cop),
                branches: compiled_branches,
                else_expr: compiled_else,
                dt,
            })
        }
    }
}
