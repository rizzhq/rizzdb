//! Vectorized `LIKE`, `CASE`, and batch selection/filtering kernels.

use super::*;

pub(super) fn eval_like_const(
    inner: &CompiledExpr,
    pattern: &str,
    negated: bool,
    batch: &ResultBatch,
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Column> {
    let col = eval_column_with_budget(inner, batch, env, budget)?;
    let n = col.len();
    let validity = col.validity();
    let compiled = rizzdb_core::LikePattern::new(pattern);
    let mut out = Vec::with_capacity(n);
    match col.data() {
        ColumnVec::Dict(d) => {
            let lut = try_dict_match_lut(d, |s| {
                Ok(compiled.matches_with_cancel(s, &mut || env.rc.check_cancel())? ^ negated)
            })?;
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

pub(super) fn eval_case_text_to_int_lut(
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

pub(super) fn eval_case_int_bands(
    col: &Column,
    bands: &[(i64, bool, i64)],
    else_val: Option<i64>,
) -> Column {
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

pub(super) fn gather_batch(batch: &ResultBatch, rows: &[usize]) -> ResultBatch {
    let cols = batch.columns().iter().map(|c| c.gather(rows)).collect();
    ResultBatch::new(cols)
}

pub(super) fn eval_case_cond(
    branches: &[(CompiledExpr, CompiledExpr)],
    else_expr: Option<&CompiledExpr>,
    dt: DataType,
    batch: &ResultBatch,
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Column> {
    let n = batch.len();

    // Fast path for the most common conditional-aggregate form:
    // `CASE WHEN <cond> THEN <int_expr_or_lit> ELSE <int_lit> END` when both sides are infallible.
    if dt == DataType::Int64
        && let [(cond, then_e)] = branches
        && !then_e.may_error()
        && else_expr.is_none_or(|e| !e.may_error())
    {
        let cond_col = eval_column_with_budget(cond, batch, env, budget)?;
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
        let cond_col = eval_column_with_budget(cond, batch, env, budget)?;
        let ColumnVec::Bool(cb) = cond_col.data() else {
            unreachable!("checked Bool CASE condition");
        };
        let cv = cond_col.validity();
        let then_col = eval_column_with_budget(then_e, batch, env, budget)?;
        let else_col = match else_expr {
            Some(e) => eval_column_with_budget(e, batch, env, budget)?,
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
        let cond_col = eval_column_with_budget(cond, cur_batch, env, budget)?;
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
                return eval_column_with_budget(then_e, batch, env, budget);
            }
            if !then_e.may_error() && matched_local.len() == cur_batch.len() {
                let then_col = eval_column_with_budget(then_e, cur_batch, env, budget)?;
                for (li, &orig_i) in matched_orig.iter().enumerate() {
                    result.set_from(orig_i, &then_col, li);
                }
            } else {
                let then_batch = gather_batch(cur_batch, &matched_local);
                let then_col = eval_column_with_budget(then_e, &then_batch, env, budget)?;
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
            return eval_column_with_budget(e, batch, env, budget);
        }
        let else_batch = gather_batch(batch, &remaining);
        let else_col = eval_column_with_budget(e, &else_batch, env, budget)?;
        for (ei, &orig_i) in remaining.iter().enumerate() {
            result.set_from(orig_i, &else_col, ei);
        }
    }
    Ok(result)
}

pub(super) fn eval_case_simple(
    operand: &CompiledExpr,
    branches: &[(CompiledExpr, CompiledExpr)],
    else_expr: Option<&CompiledExpr>,
    dt: DataType,
    batch: &ResultBatch,
    env: &Env<'_>,
    budget: rizzdb_core::DepthBudget,
) -> Result<Column> {
    let n = batch.len();
    let op_col = eval_column_with_budget(operand, batch, env, budget)?;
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
        let when_col = eval_column_with_budget(when_e, cur_batch, env, budget)?;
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
            let then_col = eval_column_with_budget(then_e, &then_batch, env, budget)?;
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
                return eval_column_with_budget(e, batch, env, budget);
            }
            let else_batch = gather_batch(batch, &remaining);
            let else_col = eval_column_with_budget(e, &else_batch, env, budget)?;
            for (ei, &orig_i) in remaining.iter().enumerate() {
                result.set_from(orig_i, &else_col, ei);
            }
        }
    }
    Ok(result)
}

#[inline]
pub(super) fn cols_slot_eq(a: &Column, ai: usize, b: &Column, bi: usize) -> bool {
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
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::DatatypeMismatch,
            message: format!(
                "filter condition must be boolean, found {:?}",
                pred.data_type()
            ),
        });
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
pub(super) fn all_valid(validity: &[bool]) -> bool {
    validity
        .chunks(64)
        .all(|c| c.iter().fold(true, |a, &b| a & b))
}
