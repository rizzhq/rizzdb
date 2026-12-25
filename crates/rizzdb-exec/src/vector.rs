//! Vectorized columnar expression compiler and evaluator feeding aggregation
//! and columnar result batches without row-by-row `Vec<Vec<Value>>` materialization.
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

use rizzdb_core::{
    Column, ColumnVec, DataType, Dict, Error, F32, F64, PhysicalType, Result, ResultBatch, Value,
};

use rizzdb_core::ast::CmpOp;

use rizzdb_sql::SqlArithOp;

use crate::expr::Env;

/// A compiled expression bound to positional column indices of an incoming [`ResultBatch`].
/// Built by [`compile_typed_expr`] and read by [`eval_column`]; each variant's doc describes
/// its fields.
#[allow(missing_docs)]
#[derive(Clone, Debug, PartialEq)]
pub enum CompiledExpr {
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
    /// `col = lit1 OR col = lit2 ...` on an integer (`Int16`/`Int32`/`Int64`) column (sorted, deduplicated).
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
    /// `CAST(expr AS DOUBLE PRECISION)` of an `Int64` expression.
    IntToFloat(Box<CompiledExpr>),
    /// A bound expression no vector kernel covers, evaluated row by row inside the batch
    /// (`eval_typed_expr`) and collected into a column of its static type.
    Row {
        expr: Box<rizzdb_sql::TypedExpr>,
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
            Self::Not(e)
            | Self::IsNull(e)
            | Self::IntToFloat(e)
            | Self::LikeConst { expr: e, .. } => e.may_error(),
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
enum CompileSkip {
    /// Subtree is an untyped `NULL` expression whose type can be supplied by a sibling hint.
    NeedsNullHint,
    /// Subtree uses an operation unsupported by the vectorized evaluator; retrying with a hint
    /// cannot succeed.
    Unsupported,
}

/// Compiles an already-bound and type-coerced [`rizzdb_sql::TypedExpr`] directly using integer
/// [`rizzdb_sql::SlotId`] coordinates (zero string column lookups).
pub fn compile_typed_expr(expr: &rizzdb_sql::TypedExpr) -> Option<CompiledExpr> {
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
        | TypedExpr::Window { .. }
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

/// Evaluates `expr` on each row of `batch` into a column of its bound type `dt` (types are
/// final after bind, ADR-0079): a value of another type is converted to `dt`.
fn eval_row_column(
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
        out.try_push(&v)
            .map_err(|message| Error::InvalidQuery { message })?;
    }
    Ok(out)
}

fn is_vec_scalar_dt(dt: DataType) -> bool {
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
            let inner = compile_typed_expr_hint(a, Some(DataType::Int64))?;
            if inner.data_type() != DataType::Int64 {
                return Err(CompileSkip::Unsupported);
            }
            Ok(CompiledExpr::IntToFloat(Box::new(inner)))
        }
        TypedExpr::Neg { expr: a, .. } => {
            let inner = compile_typed_expr_hint(a, null_hint)?;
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
        | TypedExpr::Window { .. }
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
pub fn eval_column(expr: &CompiledExpr, batch: &ResultBatch, env: &Env<'_>) -> Result<Column> {
    let n = batch.len();
    match expr {
        CompiledExpr::Col { idx, .. } => Ok(batch.columns()[*idx].clone()),
        CompiledExpr::Lit { val, dt } => Ok(lit_column(val, *dt, n)),
        CompiledExpr::BinOp { op, lhs, rhs, dt } => eval_binop(*op, lhs, rhs, *dt, batch, env),
        CompiledExpr::Neg { expr: inner, dt } => eval_neg(inner, *dt, batch, env),
        CompiledExpr::IntToFloat(inner) => {
            let col = eval_column(inner, batch, env)?;
            let ColumnVec::Int64(v) = col.data() else {
                unreachable!("checked Int64 cast operand");
            };
            #[expect(clippy::cast_precision_loss, reason = "SQL integer to double cast")]
            let out: Vec<F64> = v.iter().map(|&x| F64::new(x as f64)).collect();
            Ok(Column::typed(
                DataType::Float64,
                ColumnVec::Float64(out),
                col.validity().to_vec(),
            ))
        }
        CompiledExpr::Cmp { op, lhs, rhs } => eval_cmp(*op, lhs, rhs, batch, env),
        CompiledExpr::InTextLits { col, lits } => {
            Ok(eval_in_text_lits(&batch.columns()[*col], lits))
        }
        CompiledExpr::InIntLits { col, lits } => Ok(eval_in_int_lits(&batch.columns()[*col], lits)),
        CompiledExpr::And(a, b) => eval_and(a, b, batch, env),
        CompiledExpr::Or(a, b) => eval_or(a, b, batch, env),
        CompiledExpr::Not(a) => eval_not(a, batch, env),
        CompiledExpr::IsNull(a) => eval_is_null(a, batch, env),
        CompiledExpr::LikeConst {
            expr: inner,
            pattern,
            negated,
        } => eval_like_const(inner, pattern, *negated, batch, env),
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
        } => eval_case_cond(branches, else_expr.as_deref(), *dt, batch, env),
        CompiledExpr::CaseSimple {
            operand,
            branches,
            else_expr,
            dt,
        } => eval_case_simple(operand, branches, else_expr.as_deref(), *dt, batch, env),
        CompiledExpr::Row { expr, dt } => eval_row_column(expr, *dt, batch, env),
    }
}

fn lit_column(val: &Value, dt: DataType, n: usize) -> Column {
    if *val == Value::Null {
        return null_column(dt, n);
    }
    match (dt, val) {
        (DataType::Int16, Value::Int16(x)) => {
            Column::typed(dt, ColumnVec::Int16(vec![*x; n]), vec![true; n])
        }
        (DataType::Int32, Value::Int32(x)) => {
            Column::typed(dt, ColumnVec::Int32(vec![*x; n]), vec![true; n])
        }
        (DataType::Int64, Value::Int64(x)) => {
            Column::typed(dt, ColumnVec::Int64(vec![*x; n]), vec![true; n])
        }
        (DataType::Float32, Value::Float32(f)) => {
            Column::typed(dt, ColumnVec::Float32(vec![*f; n]), vec![true; n])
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
        PhysicalType::I16 => ColumnVec::Int16(vec![0; n]),
        PhysicalType::I32 => ColumnVec::Int32(vec![0; n]),
        PhysicalType::I64 => ColumnVec::Int64(vec![0; n]),
        PhysicalType::I128 => ColumnVec::Int128(vec![0; n]),
        PhysicalType::F32 => ColumnVec::Float32(vec![F32::new(0.0); n]),
        PhysicalType::F64 => ColumnVec::Float64(vec![F64::new(0.0); n]),
        PhysicalType::Bool => ColumnVec::Bool(vec![false; n]),
        PhysicalType::Text => ColumnVec::Text(vec![Arc::from(""); n]),
        PhysicalType::Bytes => ColumnVec::Bytes(vec![Arc::from(&[][..]); n]),
        PhysicalType::Json => {
            let null_j = rizzdb_core::Json::parse("null").expect("valid JSON");
            ColumnVec::Json(vec![null_j; n])
        }
        PhysicalType::Array => {
            let elem = match dt {
                DataType::Array(e) => e,
                _ => rizzdb_core::ArrayElemType::Text,
            };
            ColumnVec::Array(vec![rizzdb_core::ArrayVal::empty(elem); n])
        }
    };
    Column::typed(dt, data, vec![false; n])
}

#[inline]
fn arith_i16(op: SqlArithOp, a: i16, b: i16) -> Result<i16> {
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
            if a == i16::MIN && b == -1 {
                Some(0)
            } else {
                a.checked_rem(b)
            }
        }
    };
    res.ok_or(Error::NumericOverflow)
}

#[inline]
fn arith_i32(op: SqlArithOp, a: i32, b: i32) -> Result<i32> {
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
            if a == i32::MIN && b == -1 {
                Some(0)
            } else {
                a.checked_rem(b)
            }
        }
    };
    res.ok_or(Error::NumericOverflow)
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
fn arith_f32(op: SqlArithOp, a: f32, b: f32) -> Result<F32> {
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
    Ok(F32::new(res))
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
    env: &Env<'_>,
) -> Result<Column> {
    let n = batch.len();
    // Scalar-RHS fast path: avoids allocating a constant vector of length `n`.
    if let CompiledExpr::Lit { val, .. } = rhs {
        let lcol = eval_column(lhs, batch, env)?;
        if *val == Value::Null {
            return Ok(null_column(dt, n));
        }
        let lval = lcol.validity();
        return match (dt, lcol.data(), val) {
            (DataType::Int16, ColumnVec::Int16(lv), Value::Int16(rv)) => {
                let rv = *rv;
                let mut out = Vec::with_capacity(n);
                if all_valid(lval) {
                    if matches!(op, SqlArithOp::Div | SqlArithOp::Mod) && rv == 0 && n > 0 {
                        return Err(Error::DivisionByZero);
                    }
                    for &a in lv {
                        out.push(arith_i16(op, a, rv)?);
                    }
                    Ok(Column::typed(dt, ColumnVec::Int16(out), vec![true; n]))
                } else {
                    for (&a, &ok) in lv.iter().zip(lval) {
                        out.push(if ok { arith_i16(op, a, rv)? } else { 0 });
                    }
                    Ok(Column::typed(dt, ColumnVec::Int16(out), lval.to_vec()))
                }
            }
            (DataType::Int32, ColumnVec::Int32(lv), Value::Int32(rv)) => {
                let rv = *rv;
                let mut out = Vec::with_capacity(n);
                if all_valid(lval) {
                    if matches!(op, SqlArithOp::Div | SqlArithOp::Mod) && rv == 0 && n > 0 {
                        return Err(Error::DivisionByZero);
                    }
                    for &a in lv {
                        out.push(arith_i32(op, a, rv)?);
                    }
                    Ok(Column::typed(dt, ColumnVec::Int32(out), vec![true; n]))
                } else {
                    for (&a, &ok) in lv.iter().zip(lval) {
                        out.push(if ok { arith_i32(op, a, rv)? } else { 0 });
                    }
                    Ok(Column::typed(dt, ColumnVec::Int32(out), lval.to_vec()))
                }
            }
            (DataType::Int64, ColumnVec::Int64(lv), Value::Int64(rv)) => {
                let rv = *rv;
                let mut out = Vec::with_capacity(n);
                if all_valid(lval) {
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
            (DataType::Float32, ColumnVec::Float32(lv), Value::Float32(rv)) => {
                let rv = rv.get();
                let mut out = Vec::with_capacity(n);
                for (&a, &ok) in lv.iter().zip(lval) {
                    out.push(if ok {
                        arith_f32(op, a.get(), rv)?
                    } else {
                        F32::new(0.0)
                    });
                }
                Ok(Column::typed(dt, ColumnVec::Float32(out), lval.to_vec()))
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

    let lcol = eval_column(lhs, batch, env)?;
    let rcol = eval_column(rhs, batch, env)?;
    let lval = lcol.validity();
    let rval = rcol.validity();
    match (dt, lcol.data(), rcol.data()) {
        (DataType::Int16, ColumnVec::Int16(lv), ColumnVec::Int16(rv)) => {
            let mut out = Vec::with_capacity(n);
            let mut val = Vec::with_capacity(n);
            for i in 0..n {
                if lval[i] && rval[i] {
                    out.push(arith_i16(op, lv[i], rv[i])?);
                    val.push(true);
                } else {
                    out.push(0);
                    val.push(false);
                }
            }
            Ok(Column::typed(dt, ColumnVec::Int16(out), val))
        }
        (DataType::Int32, ColumnVec::Int32(lv), ColumnVec::Int32(rv)) => {
            let mut out = Vec::with_capacity(n);
            let mut val = Vec::with_capacity(n);
            for i in 0..n {
                if lval[i] && rval[i] {
                    out.push(arith_i32(op, lv[i], rv[i])?);
                    val.push(true);
                } else {
                    out.push(0);
                    val.push(false);
                }
            }
            Ok(Column::typed(dt, ColumnVec::Int32(out), val))
        }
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
        (DataType::Float32, ColumnVec::Float32(lv), ColumnVec::Float32(rv)) => {
            let mut out = Vec::with_capacity(n);
            let mut val = Vec::with_capacity(n);
            for i in 0..n {
                if lval[i] && rval[i] {
                    out.push(arith_f32(op, lv[i].get(), rv[i].get())?);
                    val.push(true);
                } else {
                    out.push(F32::new(0.0));
                    val.push(false);
                }
            }
            Ok(Column::typed(dt, ColumnVec::Float32(out), val))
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

fn eval_neg(
    inner: &CompiledExpr,
    dt: DataType,
    batch: &ResultBatch,
    env: &Env<'_>,
) -> Result<Column> {
    let col = eval_column(inner, batch, env)?;
    let n = col.len();
    let val = col.validity();
    match (dt, col.data()) {
        (DataType::Int16, ColumnVec::Int16(v)) => {
            let mut out = Vec::with_capacity(n);
            for (&x, &ok) in v.iter().zip(val) {
                if ok {
                    out.push(x.checked_neg().ok_or(Error::NumericOverflow)?);
                } else {
                    out.push(0);
                }
            }
            Ok(Column::typed(dt, ColumnVec::Int16(out), val.to_vec()))
        }
        (DataType::Int32, ColumnVec::Int32(v)) => {
            let mut out = Vec::with_capacity(n);
            for (&x, &ok) in v.iter().zip(val) {
                if ok {
                    out.push(x.checked_neg().ok_or(Error::NumericOverflow)?);
                } else {
                    out.push(0);
                }
            }
            Ok(Column::typed(dt, ColumnVec::Int32(out), val.to_vec()))
        }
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
        (DataType::Float32, ColumnVec::Float32(v)) => {
            let out: Vec<F32> = v
                .iter()
                .zip(val)
                .map(|(&f, &ok)| {
                    if ok {
                        F32::new(-f.get())
                    } else {
                        F32::new(0.0)
                    }
                })
                .collect();
            Ok(Column::typed(dt, ColumnVec::Float32(out), val.to_vec()))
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
        (ColumnVec::Int16(v), Value::Int16(rv)) => {
            let rv = *rv;
            for &x in v {
                out.push(op.holds(x.cmp(&rv)));
            }
        }
        (ColumnVec::Int32(v), Value::Int32(rv)) => {
            let rv = *rv;
            for &x in v {
                out.push(op.holds(x.cmp(&rv)));
            }
        }
        (ColumnVec::Int64(v), Value::Int64(rv)) => {
            let rv = *rv;
            for &x in v {
                out.push(op.holds(x.cmp(&rv)));
            }
        }
        (ColumnVec::Float32(v), Value::Float32(rv)) => {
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
    let mut lut = Vec::with_capacity(d.code_count().min(1 << 16));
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
    if all_valid(validity) {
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
    env: &Env<'_>,
) -> Result<Column> {
    if let CompiledExpr::Lit { val, .. } = rhs {
        let lcol = eval_column(lhs, batch, env)?;
        return Ok(eval_cmp_col_lit(&lcol, op, val));
    }
    if let CompiledExpr::Lit { val, .. } = lhs {
        let rcol = eval_column(rhs, batch, env)?;
        return Ok(eval_cmp_col_lit(&rcol, flip_cmp(op), val));
    }
    let lcol = eval_column(lhs, batch, env)?;
    let rcol = eval_column(rhs, batch, env)?;
    let n = batch.len();
    let lv = lcol.validity();
    let rv = rcol.validity();
    let mut out = Vec::with_capacity(n);
    let mut val = Vec::with_capacity(n);
    match (lcol.data(), rcol.data()) {
        (ColumnVec::Int16(a), ColumnVec::Int16(b)) => {
            for i in 0..n {
                let ok = lv[i] && rv[i];
                val.push(ok);
                out.push(ok && op.holds(a[i].cmp(&b[i])));
            }
        }
        (ColumnVec::Int32(a), ColumnVec::Int32(b)) => {
            for i in 0..n {
                let ok = lv[i] && rv[i];
                val.push(ok);
                out.push(ok && op.holds(a[i].cmp(&b[i])));
            }
        }
        (ColumnVec::Int64(a), ColumnVec::Int64(b)) => {
            for i in 0..n {
                let ok = lv[i] && rv[i];
                val.push(ok);
                out.push(ok && op.holds(a[i].cmp(&b[i])));
            }
        }
        (ColumnVec::Float32(a), ColumnVec::Float32(b)) => {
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
    let contains = |x: i64| {
        if lits.len() <= 16 {
            lits.contains(&x)
        } else {
            lits.binary_search(&x).is_ok()
        }
    };
    let out: Vec<bool> = match col.data() {
        ColumnVec::Int16(v) => v.iter().map(|&x| contains(i64::from(x))).collect(),
        ColumnVec::Int32(v) => v.iter().map(|&x| contains(i64::from(x))).collect(),
        ColumnVec::Int64(v) => v.iter().map(|&x| contains(x)).collect(),
        _ => unreachable!("InIntLits requires integer column"),
    };
    Column::typed(DataType::Bool, ColumnVec::Bool(out), validity.to_vec())
}

fn eval_and(
    a: &CompiledExpr,
    b: &CompiledExpr,
    batch: &ResultBatch,
    env: &Env<'_>,
) -> Result<Column> {
    env.rc.check_cancel()?;
    let ac = eval_column(a, batch, env)?;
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
        let bc = eval_column(b, batch, env)?;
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
        let bc = eval_column(b, &sub, env)?;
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

fn eval_or(
    a: &CompiledExpr,
    b: &CompiledExpr,
    batch: &ResultBatch,
    env: &Env<'_>,
) -> Result<Column> {
    env.rc.check_cancel()?;
    let ac = eval_column(a, batch, env)?;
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
        let bc = eval_column(b, batch, env)?;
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
        let bc = eval_column(b, &sub, env)?;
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

fn eval_not(a: &CompiledExpr, batch: &ResultBatch, env: &Env<'_>) -> Result<Column> {
    let ac = eval_column(a, batch, env)?;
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

fn eval_is_null(a: &CompiledExpr, batch: &ResultBatch, env: &Env<'_>) -> Result<Column> {
    let ac = eval_column(a, batch, env)?;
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
    env: &Env<'_>,
) -> Result<Column> {
    let col = eval_column(inner, batch, env)?;
    let n = col.len();
    let validity = col.validity();
    let compiled = rizzdb_core::LikePattern::new(pattern);
    let mut out = Vec::with_capacity(n);
    match col.data() {
        ColumnVec::Dict(d) => {
            let lut = dict_match_lut(d, |s| compiled.matches(s) ^ negated);
            env.rc.check_cancel()?;
            dict_apply_lut(d, validity, &lut, &mut out);
        }
        ColumnVec::Text(v) => {
            for (s, &ok) in v.iter().zip(validity) {
                if ok {
                    out.push(
                        compiled.matches_with_cancel(s.as_ref(), &mut || env.rc.check_cancel())?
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
            let code_cnt = d.code_count().min(1 << 16);
            let mut lut_v = Vec::with_capacity(code_cnt);
            let mut lut_ok = Vec::with_capacity(code_cnt);
            for s in d.dict.iter().chain(d.extra().iter()) {
                let (v, ok) = lookup_str(s.as_ref());
                lut_v.push(v);
                lut_ok.push(ok);
            }
            let mut out = Vec::with_capacity(n);
            if all_valid(validity) && default_valid {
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
            if all_valid(validity) && default_valid {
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
    if all_valid(validity) && default_valid {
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
    env: &Env<'_>,
) -> Result<Column> {
    let n = batch.len();

    // Fast path for the most common conditional-aggregate form:
    // `CASE WHEN <cond> THEN <int_expr_or_lit> ELSE <int_lit> END` when both sides are infallible.
    if dt == DataType::Int64
        && let [(cond, then_e)] = branches
        && !then_e.may_error()
        && else_expr.is_none_or(|e| !e.may_error())
    {
        let cond_col = eval_column(cond, batch, env)?;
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
                    if all_valid(cv) {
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
            if all_valid(cv) && all_valid(tval) {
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
        let cond_col = eval_column(cond, batch, env)?;
        let ColumnVec::Bool(cb) = cond_col.data() else {
            unreachable!("checked Bool CASE condition");
        };
        let cv = cond_col.validity();
        let then_col = eval_column(then_e, batch, env)?;
        let else_col = match else_expr {
            Some(e) => eval_column(e, batch, env)?,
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
        let cond_col = eval_column(cond, cur_batch, env)?;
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
                return eval_column(then_e, batch, env);
            }
            if !then_e.may_error() && matched_local.len() == cur_batch.len() {
                let then_col = eval_column(then_e, cur_batch, env)?;
                for (li, &orig_i) in matched_orig.iter().enumerate() {
                    result.set_from(orig_i, &then_col, li);
                }
            } else {
                let then_batch = gather_batch(cur_batch, &matched_local);
                let then_col = eval_column(then_e, &then_batch, env)?;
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
            return eval_column(e, batch, env);
        }
        let else_batch = gather_batch(batch, &remaining);
        let else_col = eval_column(e, &else_batch, env)?;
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
    env: &Env<'_>,
) -> Result<Column> {
    let n = batch.len();
    let op_col = eval_column(operand, batch, env)?;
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
        let when_col = eval_column(when_e, cur_batch, env)?;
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
            let then_col = eval_column(then_e, &then_batch, env)?;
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
                return eval_column(e, batch, env);
            }
            let else_batch = gather_batch(batch, &remaining);
            let else_col = eval_column(e, &else_batch, env)?;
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
        (ColumnVec::Int16(x), ColumnVec::Int16(y)) => x[ai] == y[bi],
        (ColumnVec::Int32(x), ColumnVec::Int32(y)) => x[ai] == y[bi],
        (ColumnVec::Int64(x), ColumnVec::Int64(y)) => x[ai] == y[bi],
        (ColumnVec::Float32(x), ColumnVec::Float32(y)) => x[ai] == y[bi],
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
pub fn filter_batch(
    batch: ResultBatch,
    post_filter: &CompiledExpr,
    env: &Env<'_>,
) -> Result<Option<ResultBatch>> {
    Ok(match filter_selection(&batch, post_filter, env)? {
        None => Some(batch),
        Some(sel) if sel.is_empty() => None,
        Some(sel) => Some(gather_batch(&batch, &sel)),
    })
}

/// The positions of the rows of `batch` that `post_filter` keeps, `None` when it keeps all.
pub(crate) fn filter_selection(
    batch: &ResultBatch,
    post_filter: &CompiledExpr,
    env: &Env<'_>,
) -> Result<Option<Vec<usize>>> {
    let pred = eval_column(post_filter, batch, env)?;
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
    Ok((sel.len() != n).then_some(sel))
}

/// Whether every value of a validity mask is set.
fn all_valid(validity: &[bool]) -> bool {
    validity
        .chunks(64)
        .all(|c| c.iter().fold(true, |a, &b| a & b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::QueryCtx;
    use rizzdb_sql::{ColumnBinding, ExprType, ScopeId, SlotId, TypedExpr};

    fn or_eq_chain(dt: DataType, lits: &[Value]) -> TypedExpr {
        let col = ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(0),
            depth: 0,
            data_type: dt,
        };
        let mut iter = lits.iter().map(|v| {
            let ty = DataType::of_literal(v).map_or(ExprType::Null, ExprType::Known);
            TypedExpr::Cmp {
                op: CmpOp::Eq,
                lhs: Box::new(TypedExpr::Column(col)),
                rhs: Box::new(TypedExpr::Literal(v.clone(), ty)),
            }
        });
        let first = iter.next().expect("non-empty");
        iter.fold(first, |a, b| TypedExpr::Or(Box::new(a), Box::new(b)))
    }

    #[test]
    fn in_int_lits_covers_int16_int32_int64_and_preserves_nulls() {
        let ctx = QueryCtx::new(0, 0);
        let env = Env {
            params: &[],
            rc: &ctx,
            catalog_funcs: None,
            scans: &[],
            cte_tables: None,
        };
        // >16 literals exercise the sorted binary-search branch; duplicates and out-of-range
        // i64 values are handled cleanly without narrowing overflow.
        let mut lits: Vec<Value> = (0..25).map(|i| Value::Int32(i * 2)).collect();
        lits.push(Value::Int32(4));
        lits.push(Value::Int64(i64::from(i32::MAX) + 1));

        for (dt, col) in [
            (
                DataType::Int16,
                Column::typed(
                    DataType::Int16,
                    ColumnVec::Int16(vec![0, 3, 4, 48, 0]),
                    vec![true, true, true, true, false],
                ),
            ),
            (
                DataType::Int32,
                Column::typed(
                    DataType::Int32,
                    ColumnVec::Int32(vec![0, 3, 4, 48, 0]),
                    vec![true, true, true, true, false],
                ),
            ),
            (
                DataType::Int64,
                Column::typed(
                    DataType::Int64,
                    ColumnVec::Int64(vec![0, 3, 4, 48, 0]),
                    vec![true, true, true, true, false],
                ),
            ),
        ] {
            let expr = or_eq_chain(dt, &lits);
            let compiled = compile_typed_expr(&expr).expect("compile");
            assert!(
                matches!(compiled, CompiledExpr::InIntLits { col: 0, ref lits } if lits.len() == 26),
                "expected InIntLits for {dt:?}, got {compiled:?}"
            );
            let batch = ResultBatch::new(vec![col]);
            let out = eval_column(&compiled, &batch, &env).expect("eval");
            let got: Vec<Value> = (0..5).map(|i| out.get(i)).collect();
            assert_eq!(
                got,
                vec![
                    Value::Bool(true),
                    Value::Bool(false),
                    Value::Bool(true),
                    Value::Bool(true),
                    Value::Null,
                ]
            );
        }

        // Presence of NULL in the IN list must not lower to InIntLits (preserves 3VL).
        let with_null = or_eq_chain(DataType::Int32, &[Value::Int32(1), Value::Null]);
        assert!(try_compile_in_or_chain(&with_null).is_none());
    }

    #[test]
    fn vectorized_int16_int32_float32_arith_neg_cmp_and_errors() {
        let ctx = QueryCtx::new(0, 0);
        let env = Env {
            params: &[],
            rc: &ctx,
            catalog_funcs: None,
            scans: &[],
            cte_tables: None,
        };
        let col_expr = |slot: usize, dt: DataType| {
            TypedExpr::Column(ColumnBinding {
                scope: ScopeId(0),
                slot: SlotId(slot),
                depth: 0,
                data_type: dt,
            })
        };
        let lit_expr = |v: Value| {
            let dt = DataType::of_literal(&v).expect("non-null");
            TypedExpr::Literal(v, ExprType::Known(dt))
        };

        // Int16: (a + 3) < 10 and -a
        let batch16 = ResultBatch::new(vec![Column::typed(
            DataType::Int16,
            ColumnVec::Int16(vec![2, 10, 0]),
            vec![true, true, false],
        )]);
        let add16 = TypedExpr::BinOp {
            op: SqlArithOp::Add,
            lhs: Box::new(col_expr(0, DataType::Int16)),
            rhs: Box::new(lit_expr(Value::Int16(3))),
            ty: ExprType::Known(DataType::Int16),
        };
        let cmp16 = TypedExpr::Cmp {
            op: CmpOp::Lt,
            lhs: Box::new(add16),
            rhs: Box::new(lit_expr(Value::Int16(10))),
        };
        let compiled = compile_typed_expr(&cmp16).expect("compile int16");
        assert!(!compiled.is_row(), "Int16 cmp/binop should be vectorized");
        let out = eval_column(&compiled, &batch16, &env).expect("eval int16");
        let got: Vec<Value> = (0..3).map(|i| out.get(i)).collect();
        assert_eq!(
            got,
            vec![Value::Bool(true), Value::Bool(false), Value::Null]
        );

        // Int32: col % 7, col <> lit, and i32::MIN % -1 == 0
        let batch32 = ResultBatch::new(vec![Column::typed(
            DataType::Int32,
            ColumnVec::Int32(vec![i32::MIN, 15, 0]),
            vec![true, true, false],
        )]);
        let mod32 = TypedExpr::BinOp {
            op: SqlArithOp::Mod,
            lhs: Box::new(col_expr(0, DataType::Int32)),
            rhs: Box::new(lit_expr(Value::Int32(-1))),
            ty: ExprType::Known(DataType::Int32),
        };
        let compiled = compile_typed_expr(&mod32).expect("compile int32");
        assert!(!compiled.is_row(), "Int32 mod should be vectorized");
        let out = eval_column(&compiled, &batch32, &env).expect("eval int32");
        assert_eq!(out.get(0), Value::Int32(0));
        assert_eq!(out.get(1), Value::Int32(0));
        assert_eq!(out.get(2), Value::Null);

        let neg32 = TypedExpr::Neg {
            expr: Box::new(col_expr(0, DataType::Int32)),
            ty: ExprType::Known(DataType::Int32),
        };
        let compiled_neg = compile_typed_expr(&neg32).expect("compile neg32");
        assert!(!compiled_neg.is_row());
        assert!(matches!(
            eval_column(&compiled_neg, &batch32, &env),
            Err(Error::NumericOverflow)
        ));

        // Float32: a * b and -a
        let batchf32 = ResultBatch::new(vec![
            Column::typed(
                DataType::Float32,
                ColumnVec::Float32(vec![F32::new(1.5), F32::new(-2.0), F32::new(0.0)]),
                vec![true, true, false],
            ),
            Column::typed(
                DataType::Float32,
                ColumnVec::Float32(vec![F32::new(2.0), F32::new(3.0), F32::new(1.0)]),
                vec![true, true, true],
            ),
        ]);
        let mulf32 = TypedExpr::BinOp {
            op: SqlArithOp::Mul,
            lhs: Box::new(col_expr(0, DataType::Float32)),
            rhs: Box::new(col_expr(1, DataType::Float32)),
            ty: ExprType::Known(DataType::Float32),
        };
        let compiled = compile_typed_expr(&mulf32).expect("compile f32");
        assert!(!compiled.is_row(), "Float32 mul should be vectorized");
        let out = eval_column(&compiled, &batchf32, &env).expect("eval f32");
        assert_eq!(out.get(0), Value::float32(3.0));
        assert_eq!(out.get(1), Value::float32(-6.0));
        assert_eq!(out.get(2), Value::Null);
    }
}
