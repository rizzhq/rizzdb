//! Vectorized column evaluation for arithmetic, comparison, `IN`, and boolean expressions.

use super::*;

/// Evaluates `expr` over an entire columnar [`ResultBatch`], returning a typed [`Column`] of
/// length `batch.len()`.
pub fn eval_column(expr: &CompiledExpr, batch: &ResultBatch, env: &Env<'_>) -> Result<Column> {
    eval_column_with_budget(
        expr,
        batch,
        env,
        rizzdb_core::DepthBudget::new(crate::expr::EVAL_MAX_DEPTH),
    )
}

/// Evaluates `expr` over an entire columnar [`ResultBatch`] under an explicit recursion
/// [`rizzdb_core::DepthBudget`].
pub fn eval_column_with_budget(
    expr: &CompiledExpr,
    batch: &ResultBatch,
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Column> {
    let budget = budget.enter("depth", || "vectorized expression evaluation".to_owned())?;
    let n = batch.len();
    match expr {
        CompiledExpr::Col { idx, .. } => Ok(batch.columns()[*idx].clone()),
        CompiledExpr::Lit { val, dt } => Ok(lit_column(val, *dt, n)),
        CompiledExpr::BinOp { op, lhs, rhs, dt } => {
            eval_binop(*op, lhs, rhs, *dt, batch, env, budget)
        }
        CompiledExpr::Neg { expr: inner, dt } => eval_neg(inner, *dt, batch, env, budget),
        CompiledExpr::IntToFloat(inner) => {
            let col = eval_column_with_budget(inner, batch, env, budget)?;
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
        CompiledExpr::Cmp { op, lhs, rhs } => eval_cmp(*op, lhs, rhs, batch, env, budget),
        CompiledExpr::InTextLits { col, lits } => {
            Ok(eval_in_text_lits(&batch.columns()[*col], lits))
        }
        CompiledExpr::InIntLits { col, lits } => Ok(eval_in_int_lits(&batch.columns()[*col], lits)),
        CompiledExpr::And(a, b) => eval_and(a, b, batch, env, budget),
        CompiledExpr::Or(a, b) => eval_or(a, b, batch, env, budget),
        CompiledExpr::Not(a) => eval_not(a, batch, env, budget),
        CompiledExpr::IsNull(a) => eval_is_null(a, batch, env, budget),
        CompiledExpr::LikeConst {
            expr: inner,
            pattern,
            negated,
        } => eval_like_const(inner, pattern, *negated, batch, env, budget),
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
        } => eval_case_cond(branches, else_expr.as_deref(), *dt, batch, env, budget),
        CompiledExpr::CaseSimple {
            operand,
            branches,
            else_expr,
            dt,
        } => eval_case_simple(
            operand,
            branches,
            else_expr.as_deref(),
            *dt,
            batch,
            env,
            budget,
        ),
        CompiledExpr::InitPlan { id, dt } => {
            if n == 0 {
                return Ok(null_column(*dt, 0));
            }
            let val = env.eval_init_scalar(*id)?;
            Ok(lit_column(&val, *dt, n))
        }
        CompiledExpr::Row { expr, dt } => eval_row_column(expr, *dt, batch, env),
    }
}

#[inline]
fn repeat_batch<T: Clone>(val: T, n: usize) -> Vec<T> {
    // alloc-bounded: batch row count (n == input batch.len())
    vec![val; n]
}

pub(super) fn lit_column(val: &Value, dt: DataType, n: usize) -> Column {
    if *val == Value::Null {
        return null_column(dt, n);
    }
    match (dt, val) {
        (DataType::Int16, Value::Int16(x)) => Column::typed(
            dt,
            ColumnVec::Int16(repeat_batch(*x, n)),
            repeat_batch(true, n),
        ),
        (DataType::Int32, Value::Int32(x)) => Column::typed(
            dt,
            ColumnVec::Int32(repeat_batch(*x, n)),
            repeat_batch(true, n),
        ),
        (DataType::Int64, Value::Int64(x)) => Column::typed(
            dt,
            ColumnVec::Int64(repeat_batch(*x, n)),
            repeat_batch(true, n),
        ),
        (DataType::Float32, Value::Float32(f)) => Column::typed(
            dt,
            ColumnVec::Float32(repeat_batch(*f, n)),
            repeat_batch(true, n),
        ),
        (DataType::Float64, Value::Float64(f)) => Column::typed(
            dt,
            ColumnVec::Float64(repeat_batch(*f, n)),
            repeat_batch(true, n),
        ),
        (DataType::Bool, Value::Bool(b)) => Column::typed(
            dt,
            ColumnVec::Bool(repeat_batch(*b, n)),
            repeat_batch(true, n),
        ),
        (DataType::Text, Value::Text(s)) => Column::typed(
            dt,
            ColumnVec::Text(repeat_batch(Arc::clone(s), n)),
            repeat_batch(true, n),
        ),
        (DataType::Bytes, Value::Bytes(b)) => Column::typed(
            dt,
            ColumnVec::Bytes(repeat_batch(Arc::clone(b), n)),
            repeat_batch(true, n),
        ),
        _ => {
            let mut c = Column::with_capacity(dt, n);
            for _ in 0..n {
                c.push(val);
            }
            c
        }
    }
}

pub(super) fn null_column(dt: DataType, n: usize) -> Column {
    let data = match dt.physical() {
        PhysicalType::I16 => ColumnVec::Int16(repeat_batch(0, n)),
        PhysicalType::I32 => ColumnVec::Int32(repeat_batch(0, n)),
        PhysicalType::I64 => ColumnVec::Int64(repeat_batch(0, n)),
        PhysicalType::I128 => ColumnVec::Int128(repeat_batch(0, n)),
        PhysicalType::Interval => ColumnVec::Interval(repeat_batch(rizzdb_core::Interval::ZERO, n)),
        PhysicalType::F32 => ColumnVec::Float32(repeat_batch(F32::new(0.0), n)),
        PhysicalType::F64 => ColumnVec::Float64(repeat_batch(F64::new(0.0), n)),
        PhysicalType::Bool => ColumnVec::Bool(repeat_batch(false, n)),
        PhysicalType::Text => ColumnVec::Text(repeat_batch(Arc::from(""), n)),
        PhysicalType::Bytes => ColumnVec::Bytes(repeat_batch(Arc::from(&[][..]), n)),
        PhysicalType::Json => {
            let null_j = rizzdb_core::Json::parse("null").expect("valid JSON");
            ColumnVec::Json(repeat_batch(null_j, n))
        }
        PhysicalType::Array => {
            let elem = match dt {
                DataType::Array(e) => e,
                _ => rizzdb_core::ArrayElemType::Text,
            };
            ColumnVec::Array(repeat_batch(rizzdb_core::ArrayVal::empty(elem), n))
        }
    };
    Column::typed(dt, data, repeat_batch(false, n))
}

#[inline]
pub(super) fn arith_i16(op: SqlArithOp, a: i16, b: i16) -> Result<i16> {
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
pub(super) fn arith_i32(op: SqlArithOp, a: i32, b: i32) -> Result<i32> {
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
pub(super) fn arith_i64(op: SqlArithOp, a: i64, b: i64) -> Result<i64> {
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
pub(super) fn arith_f32(op: SqlArithOp, a: f32, b: f32) -> Result<F32> {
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
pub(super) fn arith_f64(op: SqlArithOp, a: f64, b: f64) -> Result<F64> {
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

pub(super) fn eval_binop(
    op: SqlArithOp,
    lhs: &CompiledExpr,
    rhs: &CompiledExpr,
    dt: DataType,
    batch: &ResultBatch,
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Column> {
    let n = batch.len();
    // Scalar-RHS fast path: avoids allocating a constant vector of length `n`.
    if let CompiledExpr::Lit { val, .. } = rhs {
        let lcol = eval_column_with_budget(lhs, batch, env, budget)?;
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

    let lcol = eval_column_with_budget(lhs, batch, env, budget)?;
    let rcol = eval_column_with_budget(rhs, batch, env, budget)?;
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

pub(super) fn eval_neg(
    inner: &CompiledExpr,
    dt: DataType,
    batch: &ResultBatch,
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Column> {
    let col = eval_column_with_budget(inner, batch, env, budget)?;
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
pub(super) fn flip_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
}

pub(super) fn eval_cmp_col_lit(col: &Column, op: CmpOp, lit: &Value) -> Column {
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

pub(super) fn dict_match_lut(d: &Dict, pred: impl Fn(&str) -> bool) -> Vec<bool> {
    let mut lut = Vec::with_capacity(d.code_count().min(1 << 16));
    for s in d.dict.iter() {
        lut.push(pred(s.as_ref()));
    }
    for s in d.extra() {
        lut.push(pred(s.as_ref()));
    }
    lut
}

pub(super) fn try_dict_match_lut(
    d: &Dict,
    mut pred: impl FnMut(&str) -> Result<bool>,
) -> Result<Vec<bool>> {
    let mut lut = Vec::with_capacity(d.code_count().min(1 << 16));
    for s in d.dict.iter() {
        lut.push(pred(s.as_ref())?);
    }
    for s in d.extra() {
        lut.push(pred(s.as_ref())?);
    }
    Ok(lut)
}

#[inline]
pub(super) fn dict_apply_lut(d: &Dict, validity: &[bool], lut: &[bool], out: &mut Vec<bool>) {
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

pub(super) fn eval_cmp(
    op: CmpOp,
    lhs: &CompiledExpr,
    rhs: &CompiledExpr,
    batch: &ResultBatch,
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Column> {
    if let CompiledExpr::Lit { val, .. } = rhs {
        let lcol = eval_column_with_budget(lhs, batch, env, budget)?;
        return Ok(eval_cmp_col_lit(&lcol, op, val));
    }
    if let CompiledExpr::Lit { val, .. } = lhs {
        let rcol = eval_column_with_budget(rhs, batch, env, budget)?;
        return Ok(eval_cmp_col_lit(&rcol, flip_cmp(op), val));
    }
    let lcol = eval_column_with_budget(lhs, batch, env, budget)?;
    let rcol = eval_column_with_budget(rhs, batch, env, budget)?;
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

pub(super) fn eval_in_text_lits(col: &Column, lits: &[Arc<str>]) -> Column {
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

pub(super) fn eval_in_int_lits(col: &Column, lits: &[i64]) -> Column {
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

pub(super) fn eval_and(
    a: &CompiledExpr,
    b: &CompiledExpr,
    batch: &ResultBatch,
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Column> {
    env.rc.check_cancel()?;
    let ac = eval_column_with_budget(a, batch, env, budget)?;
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
        let bc = eval_column_with_budget(b, batch, env, budget)?;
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
        let bc = eval_column_with_budget(b, &sub, env, budget)?;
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

pub(super) fn eval_or(
    a: &CompiledExpr,
    b: &CompiledExpr,
    batch: &ResultBatch,
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Column> {
    env.rc.check_cancel()?;
    let ac = eval_column_with_budget(a, batch, env, budget)?;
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
        let bc = eval_column_with_budget(b, batch, env, budget)?;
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
        let bc = eval_column_with_budget(b, &sub, env, budget)?;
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

pub(super) fn eval_not(
    a: &CompiledExpr,
    batch: &ResultBatch,
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Column> {
    let ac = eval_column_with_budget(a, batch, env, budget)?;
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

pub(super) fn eval_is_null(
    a: &CompiledExpr,
    batch: &ResultBatch,
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Column> {
    let ac = eval_column_with_budget(a, batch, env, budget)?;
    let n = ac.len();
    let out: Vec<bool> = ac.validity().iter().map(|&v| !v).collect();
    Ok(Column::typed(
        DataType::Bool,
        ColumnVec::Bool(out),
        vec![true; n],
    ))
}
