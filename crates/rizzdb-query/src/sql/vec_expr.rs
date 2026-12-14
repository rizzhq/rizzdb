//! Vectorized columnar expression compiler and evaluator feeding directly into [`Aggregator`]
//! and columnar [`ResultSet`] outputs without row-by-row `Vec<Vec<Value>>` materialization.
//!
//! Design notes:
//! - Column references are resolved once at compile time (`ColRef -> usize`), never per row.
//! - Dictionary-compressed text columns (`ColumnVec::Dict`) evaluate `=`, `!=`, `<`, `<=`, `>`,
//!   `>=`, `IN`/`OR` lists, `LIKE`/`NOT LIKE`, and simple `CASE col WHEN <lit> THEN <lit> ...`
//!   once per distinct dictionary code and gather by the `u32` code array (inspired by DuckDB's
//!   `TryExecuteDictionaryExpression` and DataFusion's `LiteralLookupTable`).
//! - Searched `CASE` short-circuits fallible branches (`BinOp`/`Neg`) by evaluating them only on
//!   the matching row slice, preserving exact SQL error semantics (division by zero, overflow).
//! - Single-table aggregate and scan queries stream batches via `exec::run_each`, keeping memory
//!   proportional to one scan batch plus aggregate state rather than the full scan output.

use std::cmp::Ordering;
use std::sync::Arc;

use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::{
    Batch, Column, ColumnId, ColumnVec, DataType, Dict, Error, F64, PhysicalType, Result,
    ResultBatch, RowId, Value,
};

use crate::aggregate::Aggregator;
use crate::ast::{BoundAgg, BoundQuery};
use crate::kernels::Layout;
use crate::reader::Reader;
use crate::{AggFunc, CmpOp, Order, ResultSet};

use super::expr_eval::{
    col_ref_matches, group_expr_matches, resolve_col_in_meta, select_item_name,
};
use super::parser::{OrderTarget, SelectItem, SelectStmt, SqlArithOp, SqlExpr};

/// A compiled expression bound to positional column indices of an incoming [`ResultBatch`].
#[derive(Clone, Debug, PartialEq)]
pub(super) enum CompiledExpr {
    /// Direct column reference.
    Col { idx: usize, dt: DataType },
    /// Scalar literal (typed, may be `Value::Null` when unified with a sibling branch).
    Lit { val: Value, dt: DataType },
    /// Checked `Int64` or `Float64` binary arithmetic.
    BinOp {
        op: SqlArithOp,
        lhs: Box<CompiledExpr>,
        rhs: Box<CompiledExpr>,
        dt: DataType,
    },
    /// Unary negation on `Int64` or `Float64`.
    Neg {
        expr: Box<CompiledExpr>,
        dt: DataType,
    },
    /// Typed comparison producing `Bool`.
    Cmp {
        op: CmpOp,
        lhs: Box<CompiledExpr>,
        rhs: Box<CompiledExpr>,
    },
    /// `col = lit1 OR col = lit2 ...` (from `IN (...)` or explicit `OR` chains) on a `Text` column.
    InTextLits { col: usize, lits: Vec<Arc<str>> },
    /// `col = lit1 OR col = lit2 ...` on an `Int64` column.
    InIntLits { col: usize, lits: Vec<i64> },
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
        expr: Box<CompiledExpr>,
        pattern: Arc<str>,
        negated: bool,
    },
    /// `CASE col WHEN 'a' THEN 0 WHEN 'b' THEN 1 ... ELSE <opt> END` over a `Text` column.
    CaseTextToIntLut {
        col: usize,
        entries: Vec<(Arc<str>, i64)>,
        else_val: Option<i64>,
    },
    /// `CASE WHEN int_col < k0 THEN v0 WHEN int_col < k1 THEN v1 ... [ELSE ve] END` (and `<=`)
    /// with strictly ascending thresholds `k0 < k1 < ...`, evaluated via binary search in one pass
    /// without intermediate batch gathers.
    CaseIntBands {
        col: usize,
        bands: Vec<(i64, bool, i64)>,
        else_val: Option<i64>,
    },
    /// Searched `CASE WHEN cond_i THEN then_i ... [ELSE else_expr] END`.
    CaseCond {
        branches: Vec<(CompiledExpr, CompiledExpr)>,
        else_expr: Option<Box<CompiledExpr>>,
        dt: DataType,
    },
    /// Simple `CASE operand WHEN w_i THEN t_i ... [ELSE else_expr] END`.
    CaseSimple {
        operand: Box<CompiledExpr>,
        branches: Vec<(CompiledExpr, CompiledExpr)>,
        else_expr: Option<Box<CompiledExpr>>,
        dt: DataType,
    },
    /// A bound expression no vector kernel covers, evaluated row by row inside the batch
    /// (`eval_typed_expr`) and collected into a column of its static type.
    Row {
        expr: Box<rizzdb_sql::TypedExpr>,
        dt: DataType,
    },
}

impl CompiledExpr {
    pub(super) fn data_type(&self) -> DataType {
        match self {
            Self::Col { dt, .. }
            | Self::Lit { dt, .. }
            | Self::BinOp { dt, .. }
            | Self::Neg { dt, .. }
            | Self::CaseCond { dt, .. }
            | Self::CaseSimple { dt, .. }
            | Self::Row { dt, .. } => *dt,
            Self::CaseTextToIntLut { .. } | Self::CaseIntBands { .. } => DataType::Int64,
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
    /// (arithmetic overflow or division by zero) and therefore must be short-circuited in `CASE`.
    fn may_error(&self) -> bool {
        match self {
            Self::BinOp { .. } | Self::Neg { .. } | Self::Row { .. } => true,
            Self::Col { .. }
            | Self::Lit { .. }
            | Self::InTextLits { .. }
            | Self::InIntLits { .. } => false,
            Self::Cmp { lhs, rhs, .. } | Self::And(lhs, rhs) | Self::Or(lhs, rhs) => {
                lhs.may_error() || rhs.may_error()
            }
            Self::Not(e) | Self::IsNull(e) | Self::LikeConst { expr: e, .. } => e.may_error(),
            Self::CaseTextToIntLut { .. } | Self::CaseIntBands { .. } => false,
            Self::CaseCond {
                branches,
                else_expr,
                ..
            } => {
                branches.iter().any(|(w, t)| w.may_error() || t.may_error())
                    || else_expr.as_deref().is_some_and(Self::may_error)
            }
            Self::CaseSimple {
                operand,
                branches,
                else_expr,
                ..
            } => {
                operand.may_error()
                    || branches.iter().any(|(w, t)| w.may_error() || t.may_error())
                    || else_expr.as_deref().is_some_and(Self::may_error)
            }
        }
    }
}

/// Attempts to recognize an `OR`-chain of equalities on the same column against non-null literals
/// (the shape produced by `col IN ('a', 'b', ...)`).
fn try_compile_in_or_chain(expr: &rizzdb_sql::TypedExpr) -> Option<CompiledExpr> {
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
            (DataType::Int64, Value::Int64(n)) => int_lits.push(*n),
            _ => return None,
        }
    }
    let (col, dt) = target_col?;
    match dt {
        DataType::Text => Some(CompiledExpr::InTextLits {
            col,
            lits: text_lits,
        }),
        DataType::Int64 => Some(CompiledExpr::InIntLits {
            col,
            lits: int_lits,
        }),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompileSkip {
    /// Subtree is an untyped `NULL` expression whose type can be supplied by a sibling hint.
    NeedsNullHint,
    /// Subtree uses an operation unsupported by the vectorized evaluator; retrying with a hint
    /// cannot succeed.
    Unsupported,
}

/// Compiles `expr` against the input batch schema `(cols, quals)` via the unified SQL binder and
/// `TypeCoercer` (`ADR-0062`), returning `None` if `expr` uses constructs not handled by the
/// vectorized evaluator so the caller falls back cleanly to the row-based interpreter.
pub(super) fn compile_expr(
    expr: &SqlExpr,
    cols: &[(String, DataType)],
    quals: &[String],
) -> Option<CompiledExpr> {
    let bound = rizzdb_sql::bind_expr_in_meta(expr, cols, quals).ok()?;
    let coerced = rizzdb_sql::TypeCoercer::coerce_expr(bound);
    compile_typed_expr(&coerced)
}

/// Compiles an already-bound and type-coerced [`rizzdb_sql::TypedExpr`] directly using integer
/// [`rizzdb_sql::SlotId`] coordinates (zero string column lookups).
pub(super) fn compile_typed_expr(expr: &rizzdb_sql::TypedExpr) -> Option<CompiledExpr> {
    compile_typed_expr_hint(expr, None)
        .ok()
        .or_else(|| row_compiled(expr))
}

/// The per-row form of `expr`, for a bound expression over the batch's own columns only.
fn row_compiled(expr: &rizzdb_sql::TypedExpr) -> Option<CompiledExpr> {
    if !row_evaluable(expr) {
        return None;
    }
    Some(CompiledExpr::Row {
        dt: expr.describe_data_type().unwrap_or(DataType::Int64),
        expr: Box::new(expr.clone()),
    })
}

/// Whether `eval_typed_expr` can evaluate `expr` from one batch row: no outer reference,
/// aggregate, parameter, unresolved name or unmaterialized subquery.
fn row_evaluable(expr: &rizzdb_sql::TypedExpr) -> bool {
    use rizzdb_sql::TypedExpr;
    match expr {
        TypedExpr::Column(b) => b.depth == 0,
        TypedExpr::Literal(..) => true,
        TypedExpr::UnresolvedColumn(_)
        | TypedExpr::Param { .. }
        | TypedExpr::Agg { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => false,
        TypedExpr::Cast { expr, .. }
        | TypedExpr::Neg { expr, .. }
        | TypedExpr::Not(expr)
        | TypedExpr::IsNull(expr)
        | TypedExpr::InSet { expr, .. } => row_evaluable(expr),
        TypedExpr::BinOp { lhs, rhs, .. }
        | TypedExpr::Cmp { lhs, rhs, .. }
        | TypedExpr::Like {
            expr: lhs,
            pattern: rhs,
            ..
        } => row_evaluable(lhs) && row_evaluable(rhs),
        TypedExpr::And(a, b) | TypedExpr::Or(a, b) => row_evaluable(a) && row_evaluable(b),
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            operand.as_deref().is_none_or(row_evaluable)
                && branches
                    .iter()
                    .all(|(w, t)| row_evaluable(w) && row_evaluable(t))
                && else_expr.as_deref().is_none_or(row_evaluable)
        }
        TypedExpr::Func { args, .. } => args.iter().all(row_evaluable),
    }
}

/// Evaluates `expr` on each row of `batch` into a column typed by its values, as the row
/// interpreter types a result column (`reconcile_result_columns`); `dt` types an all-`NULL`
/// column. Batches of one query can differ in type, so a result with a per-row column is
/// reconciled once it is complete.
fn eval_row_column(
    expr: &rizzdb_sql::TypedExpr,
    dt: DataType,
    batch: &ResultBatch,
) -> Result<Column> {
    let n = batch.len();
    let cols = batch.columns();
    let mut row: Vec<Value> = Vec::with_capacity(cols.len());
    let mut vals: Vec<Vec<Value>> = Vec::with_capacity(n);
    for i in 0..n {
        if i & 255 == 0 {
            crate::budget::check_cancel()?;
        }
        row.clear();
        row.extend(cols.iter().map(|c| c.get(i)));
        vals.push(vec![super::expr_eval::eval_typed_expr(expr, &row, &[])?]);
    }
    let mut meta = [(String::new(), dt)];
    super::expr_eval::reconcile_result_columns(&mut meta, &mut vals)?;
    let mut out = Column::with_capacity(meta[0].1, n);
    for v in &vals {
        out.push(&v[0]);
    }
    Ok(out)
}

fn is_vec_scalar_dt(dt: DataType) -> bool {
    matches!(
        dt,
        DataType::Int64
            | DataType::Float64
            | DataType::Bool
            | DataType::Text
            | DataType::Bytes
            | DataType::Json
    )
}

fn compile_typed_expr_hint(
    expr: &rizzdb_sql::TypedExpr,
    null_hint: Option<DataType>,
) -> std::result::Result<CompiledExpr, CompileSkip> {
    use rizzdb_sql::TypedExpr;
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
            let lhs = compile_typed_expr_hint(a, null_hint);
            let rhs = match &lhs {
                Ok(l) => compile_typed_expr_hint(b, Some(l.data_type())),
                Err(CompileSkip::NeedsNullHint) => compile_typed_expr_hint(b, null_hint),
                Err(CompileSkip::Unsupported) => return Err(CompileSkip::Unsupported),
            };
            let (lhs, rhs) = match (lhs, rhs) {
                (Ok(l), Ok(r)) => (l, r),
                (Err(CompileSkip::NeedsNullHint), Ok(r)) => {
                    let l = compile_typed_expr_hint(a, Some(r.data_type()))?;
                    (l, r)
                }
                (Err(CompileSkip::NeedsNullHint), Err(CompileSkip::NeedsNullHint)) => {
                    return Err(CompileSkip::NeedsNullHint);
                }
                _ => return Err(CompileSkip::Unsupported),
            };
            let dt = lhs.data_type();
            if dt != rhs.data_type() || !matches!(dt, DataType::Int64 | DataType::Float64) {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::BinOp {
                op: *op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
                dt,
            })
        }
        TypedExpr::Neg { expr: a, .. } => {
            let inner = compile_typed_expr_hint(a, null_hint)?;
            let dt = inner.data_type();
            if !matches!(dt, DataType::Int64 | DataType::Float64) {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::Neg {
                expr: Box::new(inner),
                dt,
            })
        }
        TypedExpr::Cmp { op, lhs: a, rhs: b } => {
            let lhs = compile_typed_expr_hint(a, None);
            let rhs = match &lhs {
                Ok(l) => compile_typed_expr_hint(b, Some(l.data_type())),
                Err(CompileSkip::NeedsNullHint) => compile_typed_expr_hint(b, None),
                Err(CompileSkip::Unsupported) => return Err(CompileSkip::Unsupported),
            };
            let (lhs, rhs) = match (lhs, rhs) {
                (Ok(l), Ok(r)) => (l, r),
                (Err(CompileSkip::NeedsNullHint), Ok(r)) => {
                    let l = compile_typed_expr_hint(a, Some(r.data_type()))?;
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
                    DataType::Int64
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
            let lhs = compile_typed_expr_hint(a, Some(DataType::Bool))?;
            let rhs = compile_typed_expr_hint(b, Some(DataType::Bool))?;
            if lhs.data_type() != DataType::Bool || rhs.data_type() != DataType::Bool {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::And(Box::new(lhs), Box::new(rhs)))
        }
        TypedExpr::Or(a, b) => {
            if let Some(in_chain) = try_compile_in_or_chain(expr) {
                return Ok(in_chain);
            }
            let lhs = compile_typed_expr_hint(a, Some(DataType::Bool))?;
            let rhs = compile_typed_expr_hint(b, Some(DataType::Bool))?;
            if lhs.data_type() != DataType::Bool || rhs.data_type() != DataType::Bool {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::Or(Box::new(lhs), Box::new(rhs)))
        }
        TypedExpr::Not(a) => {
            let inner = compile_typed_expr_hint(a, Some(DataType::Bool))?;
            if inner.data_type() != DataType::Bool {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::Not(Box::new(inner)))
        }
        TypedExpr::IsNull(a) => {
            let inner = compile_typed_expr_hint(a, Some(DataType::Int64))?;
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
            let inner = compile_typed_expr_hint(subj, Some(DataType::Text))?;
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
        ),
        TypedExpr::Column(_)
        | TypedExpr::UnresolvedColumn(_)
        | TypedExpr::Func { .. }
        | TypedExpr::Cast { .. }
        | TypedExpr::Agg { .. }
        | TypedExpr::Param { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::InSet { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. } => Err(CompileSkip::Unsupported),
    }
}

fn compile_typed_case(
    operand: Option<&rizzdb_sql::TypedExpr>,
    branches: &[(rizzdb_sql::TypedExpr, rizzdb_sql::TypedExpr)],
    else_expr: Option<&rizzdb_sql::TypedExpr>,
    null_hint: Option<DataType>,
) -> std::result::Result<CompiledExpr, CompileSkip> {
    use rizzdb_sql::TypedExpr;
    if branches.is_empty() {
        return match else_expr {
            Some(e) => compile_typed_expr_hint(e, null_hint),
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
        match compile_typed_expr_hint(t, res_dt) {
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
        Some(e) => match compile_typed_expr_hint(e, res_dt) {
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
        DataType::Int64 | DataType::Float64 | DataType::Bool | DataType::Text | DataType::Bytes
    ) {
        return Err(CompileSkip::Unsupported);
    }

    let compiled_else = match (else_expr, pre_else) {
        (Some(_), Some(Some(ce))) => Some(Box::new(ce)),
        (Some(e), Some(None)) => {
            let ce = compile_typed_expr_hint(e, Some(dt))?;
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
                let cw = compile_typed_expr_hint(w, Some(DataType::Bool))?;
                if cw.data_type() != DataType::Bool {
                    return Err(CompileSkip::Unsupported);
                }
                let ct = match pre {
                    Some(ct) => ct,
                    None => {
                        let ct = compile_typed_expr_hint(t, Some(dt))?;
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
            let cop = compile_typed_expr_hint(op, None)?;
            let op_dt = cop.data_type();
            if !matches!(
                op_dt,
                DataType::Int64
                    | DataType::Float64
                    | DataType::Bool
                    | DataType::Text
                    | DataType::Bytes
            ) {
                return Err(CompileSkip::Unsupported);
            }
            let mut compiled_branches = Vec::with_capacity(branches.len());
            for ((w, t), pre) in branches.iter().zip(pre_thens) {
                let cw = compile_typed_expr_hint(w, Some(op_dt))?;
                if cw.data_type() != op_dt {
                    return Err(CompileSkip::Unsupported);
                }
                let ct = match pre {
                    Some(ct) => ct,
                    None => {
                        let ct = compile_typed_expr_hint(t, Some(dt))?;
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

/// Evaluates `expr` over an entire columnar [`ResultBatch`], returning a typed [`Column`] of
/// length `batch.len()`.
pub(super) fn eval_column(expr: &CompiledExpr, batch: &ResultBatch) -> Result<Column> {
    let n = batch.len();
    match expr {
        CompiledExpr::Col { idx, .. } => Ok(batch.columns()[*idx].clone()),
        CompiledExpr::Lit { val, dt } => Ok(lit_column(val, *dt, n)),
        CompiledExpr::BinOp { op, lhs, rhs, dt } => eval_binop(*op, lhs, rhs, *dt, batch),
        CompiledExpr::Neg { expr: inner, dt } => eval_neg(inner, *dt, batch),
        CompiledExpr::Cmp { op, lhs, rhs } => eval_cmp(*op, lhs, rhs, batch),
        CompiledExpr::InTextLits { col, lits } => {
            Ok(eval_in_text_lits(&batch.columns()[*col], lits))
        }
        CompiledExpr::InIntLits { col, lits } => Ok(eval_in_int_lits(&batch.columns()[*col], lits)),
        CompiledExpr::And(a, b) => eval_and(a, b, batch),
        CompiledExpr::Or(a, b) => eval_or(a, b, batch),
        CompiledExpr::Not(a) => eval_not(a, batch),
        CompiledExpr::IsNull(a) => eval_is_null(a, batch),
        CompiledExpr::LikeConst {
            expr: inner,
            pattern,
            negated,
        } => eval_like_const(inner, pattern, *negated, batch),
        CompiledExpr::CaseTextToIntLut {
            col,
            entries,
            else_val,
        } => Ok(eval_case_text_to_int_lut(
            &batch.columns()[*col],
            entries,
            *else_val,
        )),
        CompiledExpr::CaseIntBands {
            col,
            bands,
            else_val,
        } => Ok(eval_case_int_bands(
            &batch.columns()[*col],
            bands,
            *else_val,
        )),
        CompiledExpr::CaseCond {
            branches,
            else_expr,
            dt,
        } => eval_case_cond(branches, else_expr.as_deref(), *dt, batch),
        CompiledExpr::CaseSimple {
            operand,
            branches,
            else_expr,
            dt,
        } => eval_case_simple(operand, branches, else_expr.as_deref(), *dt, batch),
        CompiledExpr::Row { expr, dt } => eval_row_column(expr, *dt, batch),
    }
}

fn lit_column(val: &Value, dt: DataType, n: usize) -> Column {
    if *val == Value::Null {
        return null_column(dt, n);
    }
    match (dt, val) {
        (DataType::Int64, Value::Int64(x)) => {
            Column::typed(dt, ColumnVec::Int64(vec![*x; n]), vec![true; n])
        }
        (DataType::Float64, Value::Float64(f)) => {
            Column::typed(dt, ColumnVec::Float64(vec![*f; n]), vec![true; n])
        }
        (DataType::Bool, Value::Bool(b)) => {
            Column::typed(dt, ColumnVec::Bool(vec![*b; n]), vec![true; n])
        }
        (DataType::Text, Value::Text(s)) => {
            Column::typed(dt, ColumnVec::Text(vec![Arc::clone(s); n]), vec![true; n])
        }
        (DataType::Bytes, Value::Bytes(b)) => {
            Column::typed(dt, ColumnVec::Bytes(vec![Arc::clone(b); n]), vec![true; n])
        }
        _ => {
            let mut c = Column::with_capacity(dt, n);
            for _ in 0..n {
                c.push(val);
            }
            c
        }
    }
}

fn null_column(dt: DataType, n: usize) -> Column {
    let data = match dt.physical() {
        PhysicalType::I64 => ColumnVec::Int64(vec![0; n]),
        PhysicalType::I128 => ColumnVec::Int128(vec![0; n]),
        PhysicalType::F64 => ColumnVec::Float64(vec![F64::new(0.0); n]),
        PhysicalType::Bool => ColumnVec::Bool(vec![false; n]),
        PhysicalType::Text => ColumnVec::Text(vec![Arc::from(""); n]),
        PhysicalType::Bytes => ColumnVec::Bytes(vec![Arc::from(&[][..]); n]),
        PhysicalType::Json => {
            let null_j = rizzdb_core::Json::parse("null").expect("valid JSON");
            ColumnVec::Json(vec![null_j; n])
        }
    };
    Column::typed(dt, data, vec![false; n])
}

#[inline]
fn arith_i64(op: SqlArithOp, a: i64, b: i64) -> Result<i64> {
    let res = match op {
        SqlArithOp::Add => a.checked_add(b),
        SqlArithOp::Sub => a.checked_sub(b),
        SqlArithOp::Mul => a.checked_mul(b),
        SqlArithOp::Div => {
            if b == 0 {
                return Err(Error::DivisionByZero);
            }
            a.checked_div(b)
        }
        SqlArithOp::Mod => {
            if b == 0 {
                return Err(Error::DivisionByZero);
            }
            if a == i64::MIN && b == -1 {
                Some(0)
            } else {
                a.checked_rem(b)
            }
        }
    };
    res.ok_or(Error::NumericOverflow)
}

#[inline]
fn arith_f64(op: SqlArithOp, a: f64, b: f64) -> Result<F64> {
    let res = match op {
        SqlArithOp::Add => a + b,
        SqlArithOp::Sub => a - b,
        SqlArithOp::Mul => a * b,
        SqlArithOp::Div => {
            if b == 0.0 {
                return Err(Error::DivisionByZero);
            }
            a / b
        }
        SqlArithOp::Mod => {
            if b == 0.0 {
                return Err(Error::DivisionByZero);
            }
            a % b
        }
    };
    if a.is_finite() && b.is_finite() && !res.is_finite() {
        return Err(Error::NumericOverflow);
    }
    Ok(F64::new(res))
}

fn eval_binop(
    op: SqlArithOp,
    lhs: &CompiledExpr,
    rhs: &CompiledExpr,
    dt: DataType,
    batch: &ResultBatch,
) -> Result<Column> {
    let n = batch.len();
    // Scalar-RHS fast path: avoids allocating a constant vector of length `n`.
    if let CompiledExpr::Lit { val, .. } = rhs {
        let lcol = eval_column(lhs, batch)?;
        if *val == Value::Null {
            return Ok(null_column(dt, n));
        }
        let lval = lcol.validity();
        return match (dt, lcol.data(), val) {
            (DataType::Int64, ColumnVec::Int64(lv), Value::Int64(rv)) => {
                let rv = *rv;
                let mut out = Vec::with_capacity(n);
                if crate::kernels::all_valid(lval) {
                    if matches!(op, SqlArithOp::Div | SqlArithOp::Mod) && rv == 0 && n > 0 {
                        return Err(Error::DivisionByZero);
                    }
                    for &a in lv {
                        out.push(arith_i64(op, a, rv)?);
                    }
                    Ok(Column::typed(dt, ColumnVec::Int64(out), vec![true; n]))
                } else {
                    for (&a, &ok) in lv.iter().zip(lval) {
                        out.push(if ok { arith_i64(op, a, rv)? } else { 0 });
                    }
                    Ok(Column::typed(dt, ColumnVec::Int64(out), lval.to_vec()))
                }
            }
            (DataType::Float64, ColumnVec::Float64(lv), Value::Float64(rv)) => {
                let rv = rv.get();
                let mut out = Vec::with_capacity(n);
                for (&a, &ok) in lv.iter().zip(lval) {
                    out.push(if ok {
                        arith_f64(op, a.get(), rv)?
                    } else {
                        F64::new(0.0)
                    });
                }
                Ok(Column::typed(dt, ColumnVec::Float64(out), lval.to_vec()))
            }
            _ => unreachable!("checked numeric binop types"),
        };
    }

    let lcol = eval_column(lhs, batch)?;
    let rcol = eval_column(rhs, batch)?;
    let lval = lcol.validity();
    let rval = rcol.validity();
    match (dt, lcol.data(), rcol.data()) {
        (DataType::Int64, ColumnVec::Int64(lv), ColumnVec::Int64(rv)) => {
            let mut out = Vec::with_capacity(n);
            let mut val = Vec::with_capacity(n);
            for i in 0..n {
                if lval[i] && rval[i] {
                    out.push(arith_i64(op, lv[i], rv[i])?);
                    val.push(true);
                } else {
                    out.push(0);
                    val.push(false);
                }
            }
            Ok(Column::typed(dt, ColumnVec::Int64(out), val))
        }
        (DataType::Float64, ColumnVec::Float64(lv), ColumnVec::Float64(rv)) => {
            let mut out = Vec::with_capacity(n);
            let mut val = Vec::with_capacity(n);
            for i in 0..n {
                if lval[i] && rval[i] {
                    out.push(arith_f64(op, lv[i].get(), rv[i].get())?);
                    val.push(true);
                } else {
                    out.push(F64::new(0.0));
                    val.push(false);
                }
            }
            Ok(Column::typed(dt, ColumnVec::Float64(out), val))
        }
        _ => unreachable!("checked numeric binop types"),
    }
}

fn eval_neg(inner: &CompiledExpr, dt: DataType, batch: &ResultBatch) -> Result<Column> {
    let col = eval_column(inner, batch)?;
    let n = col.len();
    let val = col.validity();
    match (dt, col.data()) {
        (DataType::Int64, ColumnVec::Int64(v)) => {
            let mut out = Vec::with_capacity(n);
            for (&x, &ok) in v.iter().zip(val) {
                if ok {
                    out.push(x.checked_neg().ok_or(Error::NumericOverflow)?);
                } else {
                    out.push(0);
                }
            }
            Ok(Column::typed(dt, ColumnVec::Int64(out), val.to_vec()))
        }
        (DataType::Float64, ColumnVec::Float64(v)) => {
            let out: Vec<F64> = v
                .iter()
                .zip(val)
                .map(|(&f, &ok)| {
                    if ok {
                        F64::new(-f.get())
                    } else {
                        F64::new(0.0)
                    }
                })
                .collect();
            Ok(Column::typed(dt, ColumnVec::Float64(out), val.to_vec()))
        }
        _ => unreachable!("checked numeric neg type"),
    }
}

#[inline]
fn flip_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
}

fn eval_cmp_col_lit(col: &Column, op: CmpOp, lit: &Value) -> Column {
    let n = col.len();
    if *lit == Value::Null {
        return null_column(DataType::Bool, n);
    }
    let validity = col.validity();
    let mut out = Vec::with_capacity(n);
    match (col.data(), lit) {
        (ColumnVec::Int64(v), Value::Int64(rv)) => {
            let rv = *rv;
            for &x in v {
                out.push(op.holds(x.cmp(&rv)));
            }
        }
        (ColumnVec::Float64(v), Value::Float64(rv)) => {
            let rv = *rv;
            for &x in v {
                out.push(op.holds(x.cmp(&rv)));
            }
        }
        (ColumnVec::Bool(v), Value::Bool(rv)) => {
            let rv = *rv;
            for &x in v {
                out.push(op.holds(x.cmp(&rv)));
            }
        }
        (ColumnVec::Dict(d), Value::Text(rv)) => {
            let rv_str = rv.as_ref();
            let lut = dict_match_lut(d, |s| op.holds(s.cmp(rv_str)));
            dict_apply_lut(d, validity, &lut, &mut out);
        }
        (ColumnVec::Text(v), Value::Text(rv)) => {
            let rv_str = rv.as_ref();
            for s in v {
                out.push(op.holds(s.as_ref().cmp(rv_str)));
            }
        }
        (ColumnVec::Bytes(v), Value::Bytes(rv)) => {
            let rv_bytes = rv.as_ref();
            for b in v {
                out.push(op.holds(b.as_ref().cmp(rv_bytes)));
            }
        }
        _ => unreachable!("checked cmp column/literal types"),
    }
    Column::typed(DataType::Bool, ColumnVec::Bool(out), validity.to_vec())
}

fn dict_match_lut(d: &Dict, pred: impl Fn(&str) -> bool) -> Vec<bool> {
    let mut lut = Vec::with_capacity(d.code_count());
    for s in d.dict.iter() {
        lut.push(pred(s.as_ref()));
    }
    for s in d.extra() {
        lut.push(pred(s.as_ref()));
    }
    lut
}

#[inline]
fn dict_apply_lut(d: &Dict, validity: &[bool], lut: &[bool], out: &mut Vec<bool>) {
    if crate::kernels::all_valid(validity) {
        for &c in &d.codes {
            out.push(lut[c as usize]);
        }
    } else {
        for (&c, &ok) in d.codes.iter().zip(validity) {
            out.push(if ok { lut[c as usize] } else { false });
        }
    }
}

fn eval_cmp(
    op: CmpOp,
    lhs: &CompiledExpr,
    rhs: &CompiledExpr,
    batch: &ResultBatch,
) -> Result<Column> {
    if let CompiledExpr::Lit { val, .. } = rhs {
        let lcol = eval_column(lhs, batch)?;
        return Ok(eval_cmp_col_lit(&lcol, op, val));
    }
    if let CompiledExpr::Lit { val, .. } = lhs {
        let rcol = eval_column(rhs, batch)?;
        return Ok(eval_cmp_col_lit(&rcol, flip_cmp(op), val));
    }
    let lcol = eval_column(lhs, batch)?;
    let rcol = eval_column(rhs, batch)?;
    let n = batch.len();
    let lv = lcol.validity();
    let rv = rcol.validity();
    let mut out = Vec::with_capacity(n);
    let mut val = Vec::with_capacity(n);
    match (lcol.data(), rcol.data()) {
        (ColumnVec::Int64(a), ColumnVec::Int64(b)) => {
            for i in 0..n {
                let ok = lv[i] && rv[i];
                val.push(ok);
                out.push(ok && op.holds(a[i].cmp(&b[i])));
            }
        }
        (ColumnVec::Float64(a), ColumnVec::Float64(b)) => {
            for i in 0..n {
                let ok = lv[i] && rv[i];
                val.push(ok);
                out.push(ok && op.holds(a[i].cmp(&b[i])));
            }
        }
        (ColumnVec::Bool(a), ColumnVec::Bool(b)) => {
            for i in 0..n {
                let ok = lv[i] && rv[i];
                val.push(ok);
                out.push(ok && op.holds(a[i].cmp(&b[i])));
            }
        }
        (ColumnVec::Text(a), ColumnVec::Text(b)) => {
            for i in 0..n {
                let ok = lv[i] && rv[i];
                val.push(ok);
                out.push(ok && op.holds(a[i].as_ref().cmp(b[i].as_ref())));
            }
        }
        (ColumnVec::Dict(a), ColumnVec::Dict(b)) => {
            for i in 0..n {
                let ok = lv[i] && rv[i];
                val.push(ok);
                out.push(
                    ok && op.holds(
                        a.string(a.codes[i])
                            .as_ref()
                            .cmp(b.string(b.codes[i]).as_ref()),
                    ),
                );
            }
        }
        (ColumnVec::Dict(a), ColumnVec::Text(b)) => {
            for i in 0..n {
                let ok = lv[i] && rv[i];
                val.push(ok);
                out.push(ok && op.holds(a.string(a.codes[i]).as_ref().cmp(b[i].as_ref())));
            }
        }
        (ColumnVec::Text(a), ColumnVec::Dict(b)) => {
            for i in 0..n {
                let ok = lv[i] && rv[i];
                val.push(ok);
                out.push(ok && op.holds(a[i].as_ref().cmp(b.string(b.codes[i]).as_ref())));
            }
        }
        (ColumnVec::Bytes(a), ColumnVec::Bytes(b)) => {
            for i in 0..n {
                let ok = lv[i] && rv[i];
                val.push(ok);
                out.push(ok && op.holds(a[i].as_ref().cmp(b[i].as_ref())));
            }
        }
        _ => unreachable!("checked cmp operand types"),
    }
    Ok(Column::typed(DataType::Bool, ColumnVec::Bool(out), val))
}

fn eval_in_text_lits(col: &Column, lits: &[Arc<str>]) -> Column {
    let n = col.len();
    let validity = col.validity();
    let mut out = Vec::with_capacity(n);
    match col.data() {
        ColumnVec::Dict(d) => {
            let lut = dict_match_lut(d, |s| lits.iter().any(|l| l.as_ref() == s));
            dict_apply_lut(d, validity, &lut, &mut out);
        }
        ColumnVec::Text(v) => {
            for s in v {
                let ss = s.as_ref();
                out.push(lits.iter().any(|l| l.as_ref() == ss));
            }
        }
        _ => unreachable!("InTextLits requires Text column"),
    }
    Column::typed(DataType::Bool, ColumnVec::Bool(out), validity.to_vec())
}

fn eval_in_int_lits(col: &Column, lits: &[i64]) -> Column {
    let validity = col.validity();
    let ColumnVec::Int64(v) = col.data() else {
        unreachable!("InIntLits requires Int64 column");
    };
    let out: Vec<bool> = v.iter().map(|x| lits.contains(x)).collect();
    Column::typed(DataType::Bool, ColumnVec::Bool(out), validity.to_vec())
}

fn eval_and(a: &CompiledExpr, b: &CompiledExpr, batch: &ResultBatch) -> Result<Column> {
    let ac = eval_column(a, batch)?;
    let n = batch.len();
    let ColumnVec::Bool(ab) = ac.data() else {
        unreachable!("checked Bool AND");
    };
    let av = ac.validity();

    let mut active = Vec::with_capacity(n);
    for i in 0..n {
        if !(av[i] && !ab[i]) {
            active.push(i);
        }
    }
    if active.is_empty() {
        return Ok(ac);
    }

    let mut out = vec![false; n];
    let mut val = vec![true; n];
    if active.len() == n {
        let bc = eval_column(b, batch)?;
        let ColumnVec::Bool(bb) = bc.data() else {
            unreachable!("checked Bool AND");
        };
        let bv = bc.validity();
        for i in 0..n {
            if bv[i] && !bb[i] {
                out[i] = false;
                val[i] = true;
            } else if av[i] && bv[i] {
                out[i] = true;
                val[i] = true;
            } else {
                out[i] = false;
                val[i] = false;
            }
        }
    } else {
        let sub = gather_batch(batch, &active);
        let bc = eval_column(b, &sub)?;
        let ColumnVec::Bool(bb) = bc.data() else {
            unreachable!("checked Bool AND");
        };
        let bv = bc.validity();
        for (sub_i, &orig_i) in active.iter().enumerate() {
            if bv[sub_i] && !bb[sub_i] {
                out[orig_i] = false;
                val[orig_i] = true;
            } else if av[orig_i] && bv[sub_i] {
                out[orig_i] = true;
                val[orig_i] = true;
            } else {
                out[orig_i] = false;
                val[orig_i] = false;
            }
        }
    }
    Ok(Column::typed(DataType::Bool, ColumnVec::Bool(out), val))
}

fn eval_or(a: &CompiledExpr, b: &CompiledExpr, batch: &ResultBatch) -> Result<Column> {
    let ac = eval_column(a, batch)?;
    let n = batch.len();
    let ColumnVec::Bool(ab) = ac.data() else {
        unreachable!("checked Bool OR");
    };
    let av = ac.validity();

    let mut active = Vec::with_capacity(n);
    for i in 0..n {
        if !(av[i] && ab[i]) {
            active.push(i);
        }
    }
    if active.is_empty() {
        return Ok(ac);
    }

    let mut out = vec![true; n];
    let mut val = vec![true; n];
    if active.len() == n {
        let bc = eval_column(b, batch)?;
        let ColumnVec::Bool(bb) = bc.data() else {
            unreachable!("checked Bool OR");
        };
        let bv = bc.validity();
        for i in 0..n {
            if bv[i] && bb[i] {
                out[i] = true;
                val[i] = true;
            } else if av[i] && bv[i] {
                out[i] = false;
                val[i] = true;
            } else {
                out[i] = false;
                val[i] = false;
            }
        }
    } else {
        let sub = gather_batch(batch, &active);
        let bc = eval_column(b, &sub)?;
        let ColumnVec::Bool(bb) = bc.data() else {
            unreachable!("checked Bool OR");
        };
        let bv = bc.validity();
        for (sub_i, &orig_i) in active.iter().enumerate() {
            if bv[sub_i] && bb[sub_i] {
                out[orig_i] = true;
                val[orig_i] = true;
            } else if av[orig_i] && bv[sub_i] {
                out[orig_i] = false;
                val[orig_i] = true;
            } else {
                out[orig_i] = false;
                val[orig_i] = false;
            }
        }
    }
    Ok(Column::typed(DataType::Bool, ColumnVec::Bool(out), val))
}

fn eval_not(a: &CompiledExpr, batch: &ResultBatch) -> Result<Column> {
    let ac = eval_column(a, batch)?;
    let ColumnVec::Bool(ab) = ac.data() else {
        unreachable!("checked Bool NOT");
    };
    let out: Vec<bool> = ab.iter().map(|b| !*b).collect();
    Ok(Column::typed(
        DataType::Bool,
        ColumnVec::Bool(out),
        ac.validity().to_vec(),
    ))
}

fn eval_is_null(a: &CompiledExpr, batch: &ResultBatch) -> Result<Column> {
    let ac = eval_column(a, batch)?;
    let n = ac.len();
    let out: Vec<bool> = ac.validity().iter().map(|&v| !v).collect();
    Ok(Column::typed(
        DataType::Bool,
        ColumnVec::Bool(out),
        vec![true; n],
    ))
}

fn eval_like_const(
    inner: &CompiledExpr,
    pattern: &str,
    negated: bool,
    batch: &ResultBatch,
) -> Result<Column> {
    let col = eval_column(inner, batch)?;
    let n = col.len();
    let validity = col.validity();
    let compiled = rizzdb_core::LikePattern::new(pattern);
    let mut out = Vec::with_capacity(n);
    match col.data() {
        ColumnVec::Dict(d) => {
            let lut = dict_match_lut(d, |s| compiled.matches(s) ^ negated);
            crate::budget::check_cancel()?;
            dict_apply_lut(d, validity, &lut, &mut out);
        }
        ColumnVec::Text(v) => {
            for (s, &ok) in v.iter().zip(validity) {
                if ok {
                    out.push(
                        compiled
                            .matches_with_cancel(s.as_ref(), &mut crate::budget::check_cancel)?
                            ^ negated,
                    );
                } else {
                    out.push(false);
                }
            }
        }
        _ => unreachable!("checked Text LIKE"),
    }
    Ok(Column::typed(
        DataType::Bool,
        ColumnVec::Bool(out),
        validity.to_vec(),
    ))
}

fn eval_case_text_to_int_lut(
    col: &Column,
    entries: &[(Arc<str>, i64)],
    else_val: Option<i64>,
) -> Column {
    let n = col.len();
    let validity = col.validity();
    let default_v = else_val.unwrap_or(0);
    let default_valid = else_val.is_some();

    let lookup_str = |s: &str| -> (i64, bool) {
        for (pat, out_v) in entries {
            if pat.as_ref() == s {
                return (*out_v, true);
            }
        }
        (default_v, default_valid)
    };

    match col.data() {
        ColumnVec::Dict(d) => {
            let code_cnt = d.code_count();
            let mut lut_v = Vec::with_capacity(code_cnt);
            let mut lut_ok = Vec::with_capacity(code_cnt);
            for s in d.dict.iter().chain(d.extra().iter()) {
                let (v, ok) = lookup_str(s.as_ref());
                lut_v.push(v);
                lut_ok.push(ok);
            }
            let mut out = Vec::with_capacity(n);
            if crate::kernels::all_valid(validity) && default_valid {
                for &c in &d.codes {
                    out.push(lut_v[c as usize]);
                }
                Column::typed(DataType::Int64, ColumnVec::Int64(out), vec![true; n])
            } else {
                let mut out_val = Vec::with_capacity(n);
                for (&c, &ok) in d.codes.iter().zip(validity) {
                    if ok {
                        let ci = c as usize;
                        out.push(lut_v[ci]);
                        out_val.push(lut_ok[ci]);
                    } else {
                        out.push(default_v);
                        out_val.push(default_valid);
                    }
                }
                Column::typed(DataType::Int64, ColumnVec::Int64(out), out_val)
            }
        }
        ColumnVec::Text(v) => {
            let mut out = Vec::with_capacity(n);
            if crate::kernels::all_valid(validity) && default_valid {
                for s in v {
                    out.push(lookup_str(s.as_ref()).0);
                }
                Column::typed(DataType::Int64, ColumnVec::Int64(out), vec![true; n])
            } else {
                let mut out_val = Vec::with_capacity(n);
                for (s, &ok) in v.iter().zip(validity) {
                    if ok {
                        let (val, valid) = lookup_str(s.as_ref());
                        out.push(val);
                        out_val.push(valid);
                    } else {
                        out.push(default_v);
                        out_val.push(default_valid);
                    }
                }
                Column::typed(DataType::Int64, ColumnVec::Int64(out), out_val)
            }
        }
        _ => unreachable!("CaseTextToIntLut requires Text column"),
    }
}

fn eval_case_int_bands(col: &Column, bands: &[(i64, bool, i64)], else_val: Option<i64>) -> Column {
    let ColumnVec::Int64(vals) = col.data() else {
        unreachable!("CaseIntBands requires Int64 column");
    };
    let n = vals.len();
    let validity = col.validity();
    let (default_v, default_valid) = match else_val {
        Some(v) => (v, true),
        None => (0, false),
    };
    let lookup = |x: i64| -> (i64, bool) {
        let idx = bands.partition_point(|&(t, inc, _)| if inc { t < x } else { t <= x });
        if idx < bands.len() {
            (bands[idx].2, true)
        } else {
            (default_v, default_valid)
        }
    };
    let mut out = Vec::with_capacity(n);
    if crate::kernels::all_valid(validity) && default_valid {
        for &x in vals {
            out.push(lookup(x).0);
        }
        Column::typed(DataType::Int64, ColumnVec::Int64(out), vec![true; n])
    } else {
        let mut out_val = Vec::with_capacity(n);
        for (&x, &ok) in vals.iter().zip(validity) {
            if ok {
                let (v, vok) = lookup(x);
                out.push(v);
                out_val.push(vok);
            } else {
                out.push(default_v);
                out_val.push(default_valid);
            }
        }
        Column::typed(DataType::Int64, ColumnVec::Int64(out), out_val)
    }
}

fn gather_batch(batch: &ResultBatch, rows: &[usize]) -> ResultBatch {
    let cols = batch.columns().iter().map(|c| c.gather(rows)).collect();
    ResultBatch::new(cols)
}

fn eval_case_cond(
    branches: &[(CompiledExpr, CompiledExpr)],
    else_expr: Option<&CompiledExpr>,
    dt: DataType,
    batch: &ResultBatch,
) -> Result<Column> {
    let n = batch.len();

    // Fast path for the most common conditional-aggregate form:
    // `CASE WHEN <cond> THEN <int_expr_or_lit> ELSE <int_lit> END` when both sides are infallible.
    if dt == DataType::Int64
        && let [(cond, then_e)] = branches
        && !then_e.may_error()
        && else_expr.is_none_or(|e| !e.may_error())
    {
        let cond_col = eval_column(cond, batch)?;
        let ColumnVec::Bool(cb) = cond_col.data() else {
            unreachable!("checked Bool CASE condition");
        };
        let cv = cond_col.validity();

        // `CASE WHEN cond THEN <int_lit> ELSE <int_lit> END`
        if let CompiledExpr::Lit {
            val: Value::Int64(tv),
            ..
        } = then_e
        {
            match else_expr {
                Some(CompiledExpr::Lit {
                    val: Value::Int64(ev),
                    ..
                }) => {
                    let tv = *tv;
                    let ev = *ev;
                    let mut out = Vec::with_capacity(n);
                    if crate::kernels::all_valid(cv) {
                        for &b in cb {
                            out.push(if b { tv } else { ev });
                        }
                    } else {
                        for (&b, &ok) in cb.iter().zip(cv) {
                            out.push(if ok && b { tv } else { ev });
                        }
                    }
                    return Ok(Column::typed(
                        DataType::Int64,
                        ColumnVec::Int64(out),
                        vec![true; n],
                    ));
                }
                None
                | Some(CompiledExpr::Lit {
                    val: Value::Null, ..
                }) => {
                    let tv = *tv;
                    let mut out = Vec::with_capacity(n);
                    let mut val = Vec::with_capacity(n);
                    for (&b, &ok) in cb.iter().zip(cv) {
                        let m = ok && b;
                        out.push(if m { tv } else { 0 });
                        val.push(m);
                    }
                    return Ok(Column::typed(DataType::Int64, ColumnVec::Int64(out), val));
                }
                _ => {}
            }
        }

        // `CASE WHEN cond THEN <int_col> ELSE <int_lit> END`
        if let CompiledExpr::Col { idx, .. } = then_e
            && let Some(CompiledExpr::Lit {
                val: Value::Int64(ev),
                ..
            }) = else_expr
        {
            let ev = *ev;
            let tcol = &batch.columns()[*idx];
            let ColumnVec::Int64(tv) = tcol.data() else {
                unreachable!("checked Int64 THEN column");
            };
            let tval = tcol.validity();
            let mut out = Vec::with_capacity(n);
            if crate::kernels::all_valid(cv) && crate::kernels::all_valid(tval) {
                for i in 0..n {
                    out.push(if cb[i] { tv[i] } else { ev });
                }
                return Ok(Column::typed(
                    DataType::Int64,
                    ColumnVec::Int64(out),
                    vec![true; n],
                ));
            }
            let mut val = Vec::with_capacity(n);
            for i in 0..n {
                if cv[i] && cb[i] {
                    out.push(tv[i]);
                    val.push(tval[i]);
                } else {
                    out.push(ev);
                    val.push(true);
                }
            }
            return Ok(Column::typed(DataType::Int64, ColumnVec::Int64(out), val));
        }
    }

    // Fast path for any 1-branch infallible `CASE WHEN cond THEN then_e [ELSE else_e] END` across
    // all data types (Text, Float64, Bool, Int64, Bytes): avoids full-batch `gather_batch` copies.
    if let [(cond, then_e)] = branches
        && !then_e.may_error()
        && else_expr.is_none_or(|e| !e.may_error())
    {
        let cond_col = eval_column(cond, batch)?;
        let ColumnVec::Bool(cb) = cond_col.data() else {
            unreachable!("checked Bool CASE condition");
        };
        let cv = cond_col.validity();
        let then_col = eval_column(then_e, batch)?;
        let else_col = match else_expr {
            Some(e) => eval_column(e, batch)?,
            None => null_column(dt, n),
        };
        let mut out = null_column(dt, n);
        for i in 0..n {
            if cv[i] && cb[i] {
                out.set_from(i, &then_col, i);
            } else {
                out.set_from(i, &else_col, i);
            }
        }
        return Ok(out);
    }

    // General multi-branch vectorized CASE with exact short-circuiting over remaining rows.
    let mut result = null_column(dt, n);
    let mut remaining: Vec<usize> = (0..n).collect();
    for (cond, then_e) in branches {
        if remaining.is_empty() {
            break;
        }
        let full = remaining.len() == n;
        let sub_batch_opt = if full {
            None
        } else {
            Some(gather_batch(batch, &remaining))
        };
        let cur_batch = sub_batch_opt.as_ref().unwrap_or(batch);
        let cond_col = eval_column(cond, cur_batch)?;
        let ColumnVec::Bool(cb) = cond_col.data() else {
            unreachable!("checked Bool CASE condition");
        };
        let cv = cond_col.validity();
        let mut matched_local = Vec::new();
        let mut matched_orig = Vec::new();
        let mut next_remaining = Vec::new();
        for (li, &orig_i) in remaining.iter().enumerate() {
            if cv[li] && cb[li] {
                matched_local.push(li);
                matched_orig.push(orig_i);
            } else {
                next_remaining.push(orig_i);
            }
        }
        if !matched_local.is_empty() {
            if matched_local.len() == n && full {
                return eval_column(then_e, batch);
            }
            if !then_e.may_error() && matched_local.len() == cur_batch.len() {
                let then_col = eval_column(then_e, cur_batch)?;
                for (li, &orig_i) in matched_orig.iter().enumerate() {
                    result.set_from(orig_i, &then_col, li);
                }
            } else {
                let then_batch = gather_batch(cur_batch, &matched_local);
                let then_col = eval_column(then_e, &then_batch)?;
                for (ti, &orig_i) in matched_orig.iter().enumerate() {
                    result.set_from(orig_i, &then_col, ti);
                }
            }
        }
        remaining = next_remaining;
    }
    if !remaining.is_empty()
        && let Some(e) = else_expr
    {
        if remaining.len() == n {
            return eval_column(e, batch);
        }
        let else_batch = gather_batch(batch, &remaining);
        let else_col = eval_column(e, &else_batch)?;
        for (ei, &orig_i) in remaining.iter().enumerate() {
            result.set_from(orig_i, &else_col, ei);
        }
    }
    Ok(result)
}

fn eval_case_simple(
    operand: &CompiledExpr,
    branches: &[(CompiledExpr, CompiledExpr)],
    else_expr: Option<&CompiledExpr>,
    dt: DataType,
    batch: &ResultBatch,
) -> Result<Column> {
    let n = batch.len();
    let op_col = eval_column(operand, batch)?;
    let op_val = op_col.validity();

    let mut result = null_column(dt, n);
    // Rows where operand is NULL skip all WHEN branches and go straight to ELSE.
    let mut remaining: Vec<usize> = Vec::with_capacity(n);
    let mut null_rows: Vec<usize> = Vec::new();
    for (i, &ok) in op_val.iter().enumerate() {
        if ok {
            remaining.push(i);
        } else {
            null_rows.push(i);
        }
    }

    for (when_e, then_e) in branches {
        if remaining.is_empty() {
            break;
        }
        let full = remaining.len() == n;
        let sub_batch_opt = if full {
            None
        } else {
            Some(gather_batch(batch, &remaining))
        };
        let cur_batch = sub_batch_opt.as_ref().unwrap_or(batch);
        let when_col = eval_column(when_e, cur_batch)?;
        let wv = when_col.validity();

        let mut matched_local = Vec::new();
        let mut matched_orig = Vec::new();
        let mut next_remaining = Vec::new();
        for (li, &orig_i) in remaining.iter().enumerate() {
            let eq = wv[li] && cols_slot_eq(&op_col, orig_i, &when_col, li);
            if eq {
                matched_local.push(li);
                matched_orig.push(orig_i);
            } else {
                next_remaining.push(orig_i);
            }
        }
        if !matched_local.is_empty() {
            let then_batch = gather_batch(cur_batch, &matched_local);
            let then_col = eval_column(then_e, &then_batch)?;
            for (ti, &orig_i) in matched_orig.iter().enumerate() {
                result.set_from(orig_i, &then_col, ti);
            }
        }
        remaining = next_remaining;
    }

    if let Some(e) = else_expr {
        remaining.extend_from_slice(&null_rows);
        if !remaining.is_empty() {
            if remaining.len() == n {
                return eval_column(e, batch);
            }
            let else_batch = gather_batch(batch, &remaining);
            let else_col = eval_column(e, &else_batch)?;
            for (ei, &orig_i) in remaining.iter().enumerate() {
                result.set_from(orig_i, &else_col, ei);
            }
        }
    }
    Ok(result)
}

#[inline]
fn cols_slot_eq(a: &Column, ai: usize, b: &Column, bi: usize) -> bool {
    match (a.data(), b.data()) {
        (ColumnVec::Int64(x), ColumnVec::Int64(y)) => x[ai] == y[bi],
        (ColumnVec::Float64(x), ColumnVec::Float64(y)) => x[ai] == y[bi],
        (ColumnVec::Bool(x), ColumnVec::Bool(y)) => x[ai] == y[bi],
        (ColumnVec::Text(x), ColumnVec::Text(y)) => x[ai].as_ref() == y[bi].as_ref(),
        (ColumnVec::Dict(x), ColumnVec::Dict(y)) => {
            x.string(x.codes[ai]).as_ref() == y.string(y.codes[bi]).as_ref()
        }
        (ColumnVec::Dict(x), ColumnVec::Text(y)) => {
            x.string(x.codes[ai]).as_ref() == y[bi].as_ref()
        }
        (ColumnVec::Text(x), ColumnVec::Dict(y)) => {
            x[ai].as_ref() == y.string(y.codes[bi]).as_ref()
        }
        (ColumnVec::Bytes(x), ColumnVec::Bytes(y)) => x[ai].as_ref() == y[bi].as_ref(),
        _ => a.get(ai).sql_cmp(&b.get(bi)) == Some(Ordering::Equal),
    }
}

/// Applies a compiled boolean `post_filter` to `batch`, returning `None` if zero rows match.
fn filter_batch(batch: ResultBatch, post_filter: &CompiledExpr) -> Result<Option<ResultBatch>> {
    let pred = eval_column(post_filter, &batch)?;
    let ColumnVec::Bool(bits) = pred.data() else {
        unreachable!("post_filter must be Bool");
    };
    let val = pred.validity();
    let n = batch.len();
    let mut sel = Vec::with_capacity(n);
    for i in 0..n {
        if val[i] && bits[i] {
            sel.push(i);
        }
    }
    if sel.is_empty() {
        return Ok(None);
    }
    if sel.len() == n {
        return Ok(Some(batch));
    }
    Ok(Some(gather_batch(&batch, &sel)))
}

enum CompiledScanItem {
    Wildcard,
    /// `t.*`: the input columns of one qualifier.
    Cols(Vec<usize>),
    Expr {
        expr: CompiledExpr,
    },
}

/// An `ORDER BY` key: an output column (as the binder resolved it) or an expression over the
/// scan's input.
enum OrderKey {
    Out(usize),
    Expr(CompiledExpr),
}

struct CompiledVecScan {
    plan: super::PlainPlan,
    compiled_filter: Option<CompiledExpr>,
    compiled_items: Vec<CompiledScanItem>,
    out_meta: Vec<(String, DataType)>,
    /// `Some` when `ORDER BY` / `DISTINCT` / `LIMIT` / `OFFSET` run after the scan.
    post_ops: Option<Vec<OrderKey>>,
}

fn compile_vec_scan(
    reader: &impl Reader,
    select: &SelectStmt,
    base_stmt: &SelectStmt,
    post_filter: Option<&SqlExpr>,
    col_qualifiers: &[String],
    pushed_order_limit: bool,
) -> Option<CompiledVecScan> {
    // Only take the direct columnar output path when ORDER BY / DISTINCT / OFFSET / LIMIT are
    // either pushed into the base scan or absent; otherwise let the row path handle complex
    // expression sort keys cleanly.
    let needs_post_ops = !pushed_order_limit
        && (!select.order_by.is_empty()
            || select.distinct
            || select.offset.unwrap_or(0) > 0
            || select.limit.is_some());
    let plan = super::PlainPlan::prepare(reader, base_stmt).ok()?;
    let base_schema = plan.schema();
    let compiled_filter = match post_filter {
        Some(pf) => match compile_expr(pf, &base_schema, col_qualifiers) {
            Some(c) if c.data_type() == DataType::Bool => Some(c),
            _ => return None,
        },
        None => None,
    };

    let mut compiled_items = Vec::with_capacity(select.items.len());
    let mut out_meta: Vec<(String, DataType)> = Vec::new();
    for (i, item) in select.items.iter().enumerate() {
        match item {
            SelectItem::Wildcard => {
                compiled_items.push(CompiledScanItem::Wildcard);
                out_meta.extend_from_slice(&base_schema);
            }
            SelectItem::QualifiedWildcard(qual) => {
                let idxs: Vec<usize> = (0..base_schema.len())
                    .filter(|&i| col_qualifiers.get(i).is_some_and(|q| q == qual))
                    .collect();
                if idxs.is_empty() {
                    return None;
                }
                out_meta.extend(idxs.iter().map(|&i| base_schema[i].clone()));
                compiled_items.push(CompiledScanItem::Cols(idxs));
            }
            SelectItem::Column { col, alias } => {
                let idx = resolve_col_in_meta(col, &base_schema, col_qualifiers).ok()?;
                let dt = base_schema[idx].1;
                let name = alias.clone().unwrap_or_else(|| base_schema[idx].0.clone());
                compiled_items.push(CompiledScanItem::Expr {
                    expr: CompiledExpr::Col { idx, dt },
                });
                out_meta.push((name, dt));
            }
            SelectItem::Expr { expr, alias } => {
                let ce = compile_expr(expr, &base_schema, col_qualifiers)?;
                let dt = ce.data_type();
                let name = alias.clone().unwrap_or_else(|| format!("expr_{i}"));
                compiled_items.push(CompiledScanItem::Expr { expr: ce });
                out_meta.push((name, dt));
            }
            SelectItem::Agg { .. } => return None,
        }
        if rizzdb_sql::Limit::Columns.max() < out_meta.len() {
            return None;
        }
    }
    let post_ops = if needs_post_ops {
        Some(compile_order_keys(
            reader,
            select,
            &base_schema,
            col_qualifiers,
        )?)
    } else {
        None
    };
    Some(CompiledVecScan {
        plan,
        compiled_filter,
        compiled_items,
        out_meta,
        post_ops,
    })
}

/// Compiles `select`'s `ORDER BY` keys. The binder decides whether a key names an output
/// column (an alias, an ordinal, or a name the output resolves first) or an expression over
/// the input; an expression key compiles against the scan's input columns.
fn compile_order_keys(
    reader: &impl Reader,
    select: &SelectStmt,
    base_schema: &[(String, DataType)],
    col_qualifiers: &[String],
) -> Option<Vec<OrderKey>> {
    if select.order_by.is_empty() {
        return Some(Vec::new());
    }
    let bound = rizzdb_sql::bind_and_coerce_select(
        &crate::reader::ReaderCatalog(reader),
        select,
        rizzdb_sql::BindMode::Strict,
        &mut [],
    )
    .ok()?;
    if bound.order_by.len() != select.order_by.len() {
        return None;
    }
    let mut keys = Vec::with_capacity(select.order_by.len());
    for (item, b) in select.order_by.iter().zip(&bound.order_by) {
        keys.push(match &b.target {
            rizzdb_sql::BoundOrderTarget::OutputSlot(slot) => OrderKey::Out(slot.0),
            rizzdb_sql::BoundOrderTarget::Expr(_) => {
                let expr = match &item.target {
                    OrderTarget::Expr(e) => e.clone(),
                    OrderTarget::Col(c) => SqlExpr::Column(c.clone()),
                    OrderTarget::Ordinal(_) | OrderTarget::Agg { .. } => return None,
                };
                OrderKey::Expr(compile_expr(&expr, base_schema, col_qualifiers)?)
            }
        });
    }
    Some(keys)
}

/// Runs the scan, then `ORDER BY` (keys evaluated per batch), `DISTINCT`, `OFFSET` and `LIMIT`
/// over the collected rows.
fn exec_scan_post_ops(
    reader: &impl Reader,
    select: &SelectStmt,
    plan: super::PlainPlan,
    compiled_filter: Option<&CompiledExpr>,
    compiled_items: &[CompiledScanItem],
    mut meta: Vec<(String, DataType)>,
    keys: &[OrderKey],
) -> Result<ResultSet> {
    let width = meta.len();
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut sort_keys: Vec<Vec<Value>> = Vec::new();
    let mut guard = crate::budget::BudgetGuard::new();
    plan.stream(reader, |batch| {
        let Some((out, input)) =
            eval_vec_scan_input(compiled_filter, compiled_items, width, batch)?
        else {
            return Ok(());
        };
        let key_cols: Vec<Column> = keys
            .iter()
            .map(|k| match k {
                OrderKey::Out(i) => Ok(out.columns()[*i].clone()),
                OrderKey::Expr(e) => eval_column(e, &input),
            })
            .collect::<Result<_>>()?;
        let start = rows.len();
        rows.extend(batch_rows(&out));
        sort_keys.extend((0..out.len()).map(|i| key_cols.iter().map(|c| c.get(i)).collect()));
        if guard.metered() {
            let bytes: usize = rows[start..]
                .iter()
                .chain(&sort_keys[start..])
                .map(|r| crate::budget::row_values_bytes(r))
                .sum();
            guard.reserve(bytes)?;
        }
        Ok(())
    })?;
    if sort_keys
        .iter()
        .flatten()
        .any(|v| matches!(v, Value::Json(_)))
    {
        return Err(Error::InvalidQuery {
            message: "ORDER BY on Json".to_owned(),
        });
    }
    super::expr_eval::validate_distinct_order_by(select, &meta)?;
    super::expr_eval::apply_post_ops_with_keys(
        &mut rows,
        (!keys.is_empty()).then_some(sort_keys),
        &mut meta,
        &select.order_by,
        select.distinct,
        select.offset.unwrap_or(0),
        select.limit,
    )?;
    super::expr_eval::rows_to_result_set(meta, rows)
}

fn has_row_item(items: &[CompiledScanItem]) -> bool {
    items.iter().any(|it| {
        matches!(
            it,
            CompiledScanItem::Expr {
                expr: CompiledExpr::Row { .. }
            }
        )
    })
}

fn eval_vec_scan_batch(
    compiled_filter: Option<&CompiledExpr>,
    compiled_items: &[CompiledScanItem],
    width: usize,
    batch: ResultBatch,
) -> Result<Option<ResultBatch>> {
    Ok(eval_vec_scan_input(compiled_filter, compiled_items, width, batch)?.map(|(out, _)| out))
}

/// [`eval_vec_scan_batch`], also returning the filtered input batch (for `ORDER BY` keys).
fn eval_vec_scan_input(
    compiled_filter: Option<&CompiledExpr>,
    compiled_items: &[CompiledScanItem],
    width: usize,
    batch: ResultBatch,
) -> Result<Option<(ResultBatch, ResultBatch)>> {
    let _t = profile::timer(Phase::FilterProject);
    let batch = match compiled_filter {
        Some(pf) => match filter_batch(batch, pf)? {
            Some(b) => b,
            None => return Ok(None),
        },
        None => batch,
    };
    if batch.is_empty() {
        return Ok(None);
    }
    let mut cols = Vec::with_capacity(width);
    for item in compiled_items {
        match item {
            CompiledScanItem::Wildcard => cols.extend_from_slice(batch.columns()),
            CompiledScanItem::Cols(idxs) => {
                cols.extend(idxs.iter().map(|&i| batch.columns()[i].clone()));
            }
            CompiledScanItem::Expr { expr } => cols.push(eval_column(expr, &batch)?),
        }
    }
    Ok(Some((ResultBatch::new(cols), batch)))
}

fn batch_rows(b: &ResultBatch) -> impl Iterator<Item = Vec<Value>> + '_ {
    (0..b.len()).map(move |i| b.columns().iter().map(|c| c.get(i)).collect())
}

/// returns `Ok(None)` to fall back to the row interpreter.
pub(super) fn try_exec_scan_vectorized(
    reader: &impl Reader,
    select: &SelectStmt,
    base_stmt: &SelectStmt,
    post_filter: Option<&SqlExpr>,
    col_qualifiers: &[String],
    pushed_order_limit: bool,
) -> Result<Option<ResultSet>> {
    let Some(compiled) = compile_vec_scan(
        reader,
        select,
        base_stmt,
        post_filter,
        col_qualifiers,
        pushed_order_limit,
    ) else {
        return Ok(None);
    };
    let CompiledVecScan {
        plan,
        compiled_filter,
        compiled_items,
        out_meta,
        post_ops,
    } = compiled;
    let width = out_meta.len();
    if let Some(keys) = post_ops {
        return exec_scan_post_ops(
            reader,
            select,
            plan,
            compiled_filter.as_ref(),
            &compiled_items,
            out_meta,
            &keys,
        )
        .map(Some);
    }
    let mut out_batches: Vec<ResultBatch> = Vec::new();
    plan.stream(reader, |batch| {
        if let Some(rb) =
            eval_vec_scan_batch(compiled_filter.as_ref(), &compiled_items, width, batch)?
        {
            crate::budget::charge_result(&rb);
            crate::budget::check()?;
            out_batches.push(rb);
        }
        Ok(())
    })?;
    if has_row_item(&compiled_items) {
        // Per-row columns are typed per batch: reconcile the result's columns once.
        let rows: Vec<Vec<Value>> = out_batches.iter().flat_map(batch_rows).collect();
        return super::expr_eval::rows_to_result_set(out_meta, rows).map(Some);
    }
    Ok(Some(ResultSet::new(out_meta, out_batches)))
}

/// Streaming variant of [`try_exec_scan_vectorized`] that emits column metadata followed by each
/// evaluated [`ResultBatch`] directly into `sink` without accumulating output batches in memory.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_stream_scan_vectorized(
    reader: &impl Reader,
    select: &SelectStmt,
    base_stmt: &SelectStmt,
    post_filter: Option<&SqlExpr>,
    col_qualifiers: &[String],
    pushed_order_limit: bool,
    sink: &mut impl FnMut(super::StreamItem<'_>) -> Result<()>,
) -> Result<Option<usize>> {
    let Some(compiled) = compile_vec_scan(
        reader,
        select,
        base_stmt,
        post_filter,
        col_qualifiers,
        pushed_order_limit,
    ) else {
        return Ok(None);
    };
    if !compiled.plan.can_stream()
        || has_row_item(&compiled.compiled_items)
        || compiled.post_ops.is_some()
    {
        return Ok(None);
    }
    let CompiledVecScan {
        plan,
        compiled_filter,
        compiled_items,
        out_meta,
        ..
    } = compiled;
    sink(super::StreamItem::Columns(&out_meta))?;
    let width = out_meta.len();
    let mut total = 0usize;
    plan.stream(reader, |batch| {
        if let Some(rb) =
            eval_vec_scan_batch(compiled_filter.as_ref(), &compiled_items, width, batch)?
        {
            crate::budget::check()?;
            total += rb.len();
            sink(super::StreamItem::Batch(rb))?;
        }
        Ok(())
    })?;
    Ok(Some(total))
}

/// Attempts streaming vectorized aggregation (`exec_agg_from_rows` fast path):
/// compiles `post_filter`, `effective_group_by`, and all aggregate argument expressions once,
/// streams batches from `base_stmt` through [`eval_column`] straight into [`Aggregator::fold_all`],
/// and returns either the direct columnar [`ResultSet`] or `Ok(None)` when fallback is required.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_exec_agg_vectorized(
    reader: &impl Reader,
    select: &SelectStmt,
    base_stmt: &SelectStmt,
    post_filter: Option<&SqlExpr>,
    aggs: &[(AggFunc, Option<SqlExpr>)],
    col_qualifiers: &[String],
) -> Result<Option<ResultSet>> {
    let Ok(plan) = super::PlainPlan::prepare(reader, base_stmt) else {
        return Ok(None);
    };
    let base_schema = plan.schema();
    let effective_group_by =
        super::expr_eval::expand_group_by_aliases(select, &base_schema, col_qualifiers);

    let compiled_filter = match post_filter {
        Some(pf) => match compile_expr(pf, &base_schema, col_qualifiers) {
            Some(c) if c.data_type() == DataType::Bool => Some(c),
            _ => return Ok(None),
        },
        None => None,
    };

    // Compile all GROUP BY expressions and aggregate input expressions, deduplicating identical
    // expressions (local CSE) so repeated sub-expressions are evaluated once per batch.
    let mut eval_exprs: Vec<CompiledExpr> = Vec::new();
    let mut intern = |ce: CompiledExpr| -> usize {
        if let Some(pos) = eval_exprs.iter().position(|e| e == &ce) {
            pos
        } else {
            let pos = eval_exprs.len();
            eval_exprs.push(ce);
            pos
        }
    };

    let mut group_slots: Vec<ColumnId> = Vec::with_capacity(effective_group_by.len());
    let mut agg_output: Vec<(String, DataType)> =
        Vec::with_capacity(effective_group_by.len() + aggs.len());

    for (gi, g) in effective_group_by.iter().enumerate() {
        let Some(ce) = compile_expr(g, &base_schema, col_qualifiers) else {
            return Ok(None);
        };
        let dt = ce.data_type();
        // Let the row path emit the exact "GROUP BY on Json" error if any rows arrive.
        if dt == DataType::Json {
            return Ok(None);
        }
        let slot = intern(ce);
        let Ok(slot_u16) = u16::try_from(slot) else {
            return Ok(None);
        };
        group_slots.push(ColumnId::new(slot_u16));
        let name = match g {
            SqlExpr::Column(c) => resolve_col_in_meta(c, &base_schema, col_qualifiers)
                .map(|i| base_schema[i].0.clone())
                .unwrap_or_else(|_| format!("group_{gi}")),
            _ => format!("group_{gi}"),
        };
        agg_output.push((name, dt));
    }

    let mut bound_aggs: Vec<BoundAgg> = Vec::with_capacity(aggs.len());
    for (ai, (func, arg)) in aggs.iter().enumerate() {
        let (col_id, input_dt, out_dt) = match arg {
            None => (None, DataType::Int64, DataType::Int64),
            Some(arg_expr) => {
                let Some(ce) = compile_expr(arg_expr, &base_schema, col_qualifiers) else {
                    return Ok(None);
                };
                let dt = ce.data_type();
                let Some(out_dt) = func.output_type(dt) else {
                    // Invalid aggregate input type (e.g. SUM on Text) -> fall back so the row
                    // interpreter raises the exact expected InvalidQuery message.
                    return Ok(None);
                };
                let slot = intern(ce);
                let Ok(slot_u16) = u16::try_from(slot) else {
                    return Ok(None);
                };
                (Some(ColumnId::new(slot_u16)), dt, out_dt)
            }
        };
        bound_aggs.push(BoundAgg {
            func: *func,
            column: col_id,
            input: input_dt,
        });
        agg_output.push((format!("agg_{ai}"), out_dt));
    }

    // Check if the outer SELECT items map directly to Aggregator output columns (no HAVING, no
    // post-aggregate arithmetic like `SUM(a) / COUNT(*)`, no DISTINCT/OFFSET) so we can return
    // Aggregator's columnar ResultBatch directly AND push ORDER BY / LIMIT straight into it.
    let direct_proj = build_direct_agg_projection(select, &effective_group_by, aggs, &agg_output);

    let (agg_order_by, agg_limit) = match &direct_proj {
        Some(dp) => (dp.order_by.clone(), select.limit),
        None => (Vec::new(), None),
    };

    let bound = BoundQuery {
        filter: None,
        select: Vec::new(),
        group_by: group_slots,
        aggs: bound_aggs,
        order_by: agg_order_by,
        limit: agg_limit,
        output: agg_output.clone(),
    };

    let needed: Vec<ColumnId> = (0..eval_exprs.len())
        .map(|i| ColumnId::new(u16::try_from(i).expect("eval_exprs fit in u16")))
        .collect();
    let layout = Layout(&needed);
    let mut agg = Aggregator::new(&bound);

    // Stream batches from `base_stmt`: evaluate compiled expressions under FilterProject, then
    // fold straight into `Aggregator` under Aggregate.
    plan.stream(reader, |batch| {
        let filtered = {
            let _t = profile::timer(Phase::FilterProject);
            let batch = match &compiled_filter {
                Some(pf) => match filter_batch(batch, pf)? {
                    Some(b) => b,
                    None => return Ok(()),
                },
                None => batch,
            };
            if batch.is_empty() {
                return Ok(());
            }
            let len = batch.len();
            let mut cols = Vec::with_capacity(eval_exprs.len());
            for expr in &eval_exprs {
                cols.push(eval_column(expr, &batch)?);
            }
            (cols, len)
        };
        let (cols, len) = filtered;
        {
            let _t = profile::timer(Phase::Aggregate);
            profile::count(Counter::AggregateRows, len as u64);
            let synth = Batch {
                row_ids: (0..len as u64).map(RowId::new).collect(),
                columns: cols,
            };
            agg.fold_all(&layout, &synth);
        }
        crate::budget::check()
    })?;

    let (finished, _) = {
        let _t = profile::timer(Phase::Aggregate);
        agg.finish()?
    };

    if let Some(first) = finished.as_ref() {
        for ((_, dt), col) in agg_output.iter_mut().zip(first.columns()) {
            *dt = col.data_type();
        }
    }

    if let Some(mut dp) = direct_proj {
        let batches = match finished {
            None => Vec::new(),
            Some(rb) => {
                let src = rb.columns();
                let out_cols: Vec<Column> = dp.positions.iter().map(|&p| src[p].clone()).collect();
                for ((_, dt), col) in dp.out_meta.iter_mut().zip(&out_cols) {
                    *dt = col.data_type();
                }
                vec![ResultBatch::new(out_cols)]
            }
        };
        return Ok(Some(ResultSet::new(dp.out_meta, batches)));
    }

    // Complex HAVING / post-agg arithmetic / DISTINCT / OFFSET: only the compact grouped output
    // rows (typically a handful of groups) pass into `finish_agg_rows`.
    let _t = profile::timer(Phase::Aggregate);
    let agg_rs = ResultSet::new(agg_output.clone(), finished.into_iter().collect());
    let agg_rows = agg_rs.to_rows();
    let agg_specs: Vec<super::expr_eval::AggSpec> = aggs
        .iter()
        .map(|(f, a)| super::expr_eval::AggSpec::Std(*f, a.clone()))
        .collect();
    super::expr_eval::finish_agg_rows(
        select,
        &agg_specs,
        &agg_output,
        &agg_rows,
        &effective_group_by,
    )
    .map(Some)
}

/// Streams the scan through compiled expressions and folds every row into the general
/// accumulators (`STRING_AGG`, `SUM` widening on overflow, `MIN`/`MAX` on any comparable
/// type), for aggregates the columnar [`Aggregator`] does not cover. Returns `Ok(None)` only
/// when the scan cannot be planned or an expression cannot be compiled.
pub(super) fn try_exec_agg_states(
    reader: &impl Reader,
    select: &SelectStmt,
    base_stmt: &SelectStmt,
    post_filter: Option<&SqlExpr>,
    aggs: &[super::expr_eval::AggSpec],
    col_qualifiers: &[String],
) -> Result<Option<ResultSet>> {
    use super::expr_eval::{AggSpec, ExprAggState, SqlSetValue};
    use std::collections::HashMap;

    let Ok(plan) = super::PlainPlan::prepare(reader, base_stmt) else {
        return Ok(None);
    };
    let base_schema = plan.schema();
    let effective_group_by =
        super::expr_eval::expand_group_by_aliases(select, &base_schema, col_qualifiers);
    let compile = |e: &SqlExpr| compile_expr(e, &base_schema, col_qualifiers);
    let compiled_filter = match post_filter {
        Some(pf) => match compile(pf) {
            Some(c) if c.data_type() == DataType::Bool => Some(c),
            _ => return Ok(None),
        },
        None => None,
    };
    let Some(group_exprs) = effective_group_by
        .iter()
        .map(compile)
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    // Per aggregate: the argument and (STRING_AGG) delimiter columns, or none for COUNT(*).
    let mut arg_exprs: Vec<(Option<CompiledExpr>, Option<CompiledExpr>)> = Vec::new();
    for spec in aggs {
        arg_exprs.push(match spec {
            AggSpec::Std(_, None) => (None, None),
            AggSpec::Std(_, Some(e)) => (compile(e), None),
            AggSpec::StringAgg { expr, delim, .. } => (compile(expr), compile(delim)),
        });
        let ok = match (spec, arg_exprs.last()) {
            (AggSpec::Std(_, None), _) => true,
            (AggSpec::Std(_, Some(_)), Some((a, _))) => a.is_some(),
            (AggSpec::StringAgg { .. }, Some((a, d))) => a.is_some() && d.is_some(),
            _ => false,
        };
        if !ok {
            return Ok(None);
        }
    }

    let mut group_map: HashMap<Vec<SqlSetValue>, usize> = HashMap::new();
    let mut groups: Vec<(Vec<Value>, Vec<ExprAggState>)> = Vec::new();
    let metered = crate::budget::metered();
    let mut guard = crate::budget::BudgetGuard::new();
    let mut pending = 0usize;
    plan.stream(reader, |batch| {
        let batch = match &compiled_filter {
            Some(pf) => match filter_batch(batch, pf)? {
                Some(b) => b,
                None => return Ok(()),
            },
            None => batch,
        };
        if batch.is_empty() {
            return Ok(());
        }
        let _t = profile::timer(Phase::Aggregate);
        profile::count(Counter::AggregateRows, batch.len() as u64);
        let keys = group_exprs
            .iter()
            .map(|e| eval_column(e, &batch))
            .collect::<Result<Vec<_>>>()?;
        let eval_opt =
            |e: &Option<CompiledExpr>| e.as_ref().map(|e| eval_column(e, &batch)).transpose();
        let args = arg_exprs
            .iter()
            .map(|(a, d)| Ok((eval_opt(a)?, eval_opt(d)?)))
            .collect::<Result<Vec<_>>>()?;
        for i in 0..batch.len() {
            let mut key = Vec::with_capacity(keys.len());
            let mut key_set = Vec::with_capacity(keys.len());
            for k in &keys {
                let v = k.get(i);
                if matches!(v, Value::Json(_)) {
                    return Err(super::expr_eval::invalid("GROUP BY on Json"));
                }
                key_set.push(SqlSetValue(v.clone()));
                key.push(v);
            }
            let gid = match group_map.get(&key_set) {
                Some(&id) => id,
                None => {
                    let id = groups.len();
                    if metered {
                        let kb: usize = key.iter().map(crate::budget::value_bytes).sum();
                        pending += crate::budget::GROUP_BYTES + kb * 2 + aggs.len() * 64;
                        if pending >= 64 * 1024 {
                            guard.reserve(pending)?;
                            pending = 0;
                        }
                    }
                    group_map.insert(key_set, id);
                    groups.push((key, aggs.iter().map(ExprAggState::new).collect()));
                    id
                }
            };
            for (state, (a, d)) in groups[gid].1.iter_mut().zip(&args) {
                match (a, d) {
                    (None, _) => state.push_star(),
                    (Some(a), None) => state.push(a.get(i))?,
                    (Some(a), Some(d)) => state.push_string_agg(a.get(i), d.get(i))?,
                }
            }
        }
        crate::budget::check()
    })?;
    if metered && pending > 0 {
        guard.reserve(pending)?;
    }
    if groups.is_empty() && effective_group_by.is_empty() {
        groups.push((Vec::new(), aggs.iter().map(ExprAggState::new).collect()));
    }
    let mut agg_rows: Vec<Vec<Value>> = Vec::with_capacity(groups.len());
    for (mut key, states) in groups {
        for state in states {
            key.push(state.finish()?);
        }
        agg_rows.push(key);
    }
    let agg_cols = super::expr_eval::build_agg_base_cols(
        &effective_group_by,
        aggs,
        &base_schema,
        col_qualifiers,
        &agg_rows,
    );
    super::expr_eval::finish_agg_rows(select, aggs, &agg_cols, &agg_rows, &effective_group_by)
        .map(Some)
}

struct DirectAggProjection {
    positions: Vec<usize>,
    out_meta: Vec<(String, DataType)>,
    order_by: Vec<(usize, Order)>,
}

fn build_direct_agg_projection(
    select: &SelectStmt,
    effective_group_by: &[SqlExpr],
    aggs: &[(AggFunc, Option<SqlExpr>)],
    agg_output: &[(String, DataType)],
) -> Option<DirectAggProjection> {
    if select.having.is_some() || select.distinct || select.offset.unwrap_or(0) > 0 {
        return None;
    }
    let gb_len = effective_group_by.len();

    let find_group = |expr: &SqlExpr| -> Option<usize> {
        effective_group_by
            .iter()
            .position(|g| group_expr_matches(expr, g))
    };
    let find_agg = |func: AggFunc, arg: Option<&SqlExpr>| -> Option<usize> {
        aggs.iter()
            .position(|(f, a)| *f == func && a.as_ref() == arg)
            .map(|p| gb_len + p)
    };

    let find_unique_group_col = |col: &rizzdb_sql::ColRef| -> Option<usize> {
        let mut hit = None;
        for (idx, g) in effective_group_by.iter().enumerate() {
            if matches!(g, SqlExpr::Column(gc) if col_ref_matches(col, gc)) {
                if hit.is_some() {
                    return None;
                }
                hit = Some(idx);
            }
        }
        hit
    };

    let mut positions = Vec::with_capacity(select.items.len());
    let mut out_meta = Vec::with_capacity(select.items.len());
    for (i, item) in select.items.iter().enumerate() {
        let pos = match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => return None,
            SelectItem::Column { col, .. } => find_unique_group_col(col)?,
            SelectItem::Agg { func, col, .. } => {
                let arg = col.clone().map(SqlExpr::Column);
                find_agg(*func, arg.as_ref())?
            }
            SelectItem::Expr { expr, .. } => {
                if let Some(p) = find_group(expr) {
                    p
                } else if let SqlExpr::Agg { func, arg } = expr {
                    find_agg(*func, arg.as_deref())?
                } else {
                    return None;
                }
            }
        };
        positions.push(pos);
        out_meta.push((select_item_name(item, i), agg_output[pos].1));
    }

    let mut order_by = Vec::with_capacity(select.order_by.len());
    for o in &select.order_by {
        let pos = match &o.target {
            OrderTarget::Ordinal(ord) => {
                let idx = ord.checked_sub(1)?;
                *positions.get(idx)?
            }
            OrderTarget::Col(c) => {
                // Match output alias first (must be unique), then GROUP BY column.
                if c.table.is_none() {
                    let mut hit = None;
                    let mut count = 0usize;
                    for (idx, (name, _)) in out_meta.iter().enumerate() {
                        if *name == c.column {
                            hit = Some(idx);
                            count += 1;
                        }
                    }
                    if count > 1 {
                        return None;
                    }
                    if let Some(out_i) = hit {
                        positions[out_i]
                    } else {
                        find_unique_group_col(c)?
                    }
                } else {
                    find_unique_group_col(c)?
                }
            }
            OrderTarget::Agg { func, col } => {
                let arg = col.clone().map(SqlExpr::Column);
                find_agg(*func, arg.as_ref())?
            }
            OrderTarget::Expr(e) => {
                if let Some(p) = find_group(e) {
                    p
                } else if let SqlExpr::Agg { func, arg } = e {
                    find_agg(*func, arg.as_deref())?
                } else {
                    return None;
                }
            }
        };
        order_by.push((pos, o.order));
    }

    Some(DirectAggProjection {
        positions,
        out_meta,
        order_by,
    })
}
