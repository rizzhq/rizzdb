//! Single-partition window evaluators (in-memory and spilled `SpillFile` streaming paths),
//! decomposed by function family for low complexity and $O(m)$ sliding execution.

use std::collections::VecDeque;

use rizzdb_core::ast::AggFunc;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{Error, Result, Value};
use rizzdb_sql::{TypedExpr, WindowFrame, WindowFrameBound, WindowFrameUnits, WindowFunc};
use rizzdb_txn::SpillFile;

use crate::agg::AggState;
use crate::expr::{self, Env};
use crate::storage::Storage;

use super::WindowCall;
use super::frame::{
    NonNullRange, compute_peer_groups, const_nonneg_int_offset, const_signed_int_offset,
    default_frame, eval_nonneg_int_offset, eval_range_offset, frame_bounds, keys_equal,
};
use super::sliding::{InvertibleAgg, MonotonicDeque};

/// Evaluates `call` over one contiguous in-memory sorted partition, writing outputs into `out`
/// and charging newly allocated value bytes to `held`.
pub(crate) fn eval_partition_in_mem(
    call: &WindowCall,
    rows: &[Vec<Value>],
    o_keys: &[Vec<Value>],
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let m = rows.len();
    let has_order = !call.over.order_by.is_empty();
    let (peer_groups, row_peer) = compute_peer_groups(o_keys, has_order);
    let out = match call.func {
        WindowFunc::RowNumber
        | WindowFunc::Rank
        | WindowFunc::DenseRank
        | WindowFunc::PercentRank
        | WindowFunc::CumeDist
        | WindowFunc::Ntile => eval_ranking(call, rows, &peer_groups, &row_peer, env, held)?,
        WindowFunc::Lag | WindowFunc::Lead => eval_lag_lead(call, rows, env, held)?,
        WindowFunc::FirstValue | WindowFunc::LastValue | WindowFunc::NthValue => {
            let def = default_frame(has_order);
            let frame = call.over.frame.as_ref().unwrap_or(&def);
            let non_null = NonNullRange::from_keys(o_keys);
            eval_value_nav(
                call,
                frame,
                rows,
                o_keys,
                &peer_groups,
                &row_peer,
                non_null,
                env,
                held,
            )?
        }
        WindowFunc::Agg(agg_func) => {
            let def = default_frame(has_order);
            let frame = call.over.frame.as_ref().unwrap_or(&def);
            let non_null = NonNullRange::from_keys(o_keys);
            eval_agg(
                call,
                agg_func,
                frame,
                rows,
                o_keys,
                &peer_groups,
                &row_peer,
                non_null,
                env,
                held,
            )?
        }
    };
    let _ = m;
    Ok(out)
}

fn push_metered_value(out: &mut Vec<Value>, val: Value, held: &mut Reservation<'_>) -> Result<()> {
    held.grow(value_bytes(&val).saturating_add(std::mem::size_of::<Value>()))?;
    out.push(val);
    Ok(())
}

fn eval_ranking(
    call: &WindowCall,
    rows: &[Vec<Value>],
    peer_groups: &[(usize, usize)],
    row_peer: &[usize],
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let m = rows.len();
    held.grow(m.saturating_mul(std::mem::size_of::<Value>()))?;
    let mut out = Vec::new();
    match call.func {
        WindowFunc::RowNumber => {
            for i in 0..m {
                out.push(Value::Int64((i + 1) as i64));
            }
        }
        WindowFunc::Rank => {
            for &g in row_peer {
                out.push(Value::Int64((peer_groups[g].0 + 1) as i64));
            }
        }
        WindowFunc::DenseRank => {
            for &g in row_peer {
                out.push(Value::Int64((g + 1) as i64));
            }
        }
        WindowFunc::PercentRank => {
            let denom = (m.saturating_sub(1)) as f64;
            for &g in row_peer {
                let v = if m <= 1 {
                    0.0
                } else {
                    (peer_groups[g].0 as f64) / denom
                };
                out.push(Value::float(v));
            }
        }
        WindowFunc::CumeDist => {
            let mf = m as f64;
            for &g in row_peer {
                let ratio = (peer_groups[g].1 as f64) / mf;
                out.push(Value::float(ratio));
            }
        }
        WindowFunc::Ntile => {
            for (i, row) in rows.iter().enumerate() {
                if i.is_multiple_of(256) {
                    env.rc.check_cancel()?;
                }
                out.push(eval_ntile_row(&call.args[0], row, i, m, env)?);
            }
        }
        _ => unreachable!(),
    }
    Ok(out)
}

fn eval_ntile_row(
    arg: &TypedExpr,
    row: &[Value],
    i: usize,
    m: usize,
    env: &Env<'_>,
) -> Result<Value> {
    let nv = expr::eval_row(arg, row, &[], env)?;
    if nv == Value::Null {
        return Ok(Value::Null);
    }
    let n_buckets = nv.as_i64().ok_or_else(|| Error::InvalidQuery {
        message: "NTILE argument must be an integer".to_owned(),
    })?;
    if n_buckets <= 0 {
        return Err(Error::InvalidQuery {
            message: "argument of ntile must be greater than zero".to_owned(),
        });
    }
    let nb = n_buckets as usize;
    let base = m / nb;
    let rem = m % nb;
    let bucket = if i < rem * (base + 1) {
        i / (base + 1) + 1
    } else {
        rem + (i - rem * (base + 1)) / base.max(1) + 1
    };
    Ok(Value::Int64(bucket as i64))
}

fn eval_lag_lead(
    call: &WindowCall,
    rows: &[Vec<Value>],
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let m = rows.len();
    let is_lead = call.func == WindowFunc::Lead;
    let mut vals_held = Reservation::new(env.rc);
    let mut vals = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let v = expr::eval_row(&call.args[0], row, &[], env)?;
        push_metered_value(&mut vals, v, &mut vals_held)?;
    }
    let mut out = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let offset_opt = if let Some(off_e) = call.args.get(1) {
            let ov = expr::eval_row(off_e, row, &[], env)?;
            if ov == Value::Null {
                None
            } else {
                Some(ov.as_i64().ok_or_else(|| Error::InvalidQuery {
                    message: "LAG/LEAD offset must be an integer".to_owned(),
                })?)
            }
        } else {
            Some(1i64)
        };
        let val = match offset_opt {
            None => Value::Null,
            Some(off) => {
                let target = if is_lead {
                    (i as i128) + i128::from(off)
                } else {
                    (i as i128) - i128::from(off)
                };
                if target >= 0 && (target as usize) < m {
                    vals[target as usize].clone()
                } else if let Some(def_e) = call.args.get(2) {
                    expr::eval_row(def_e, row, &[], env)?
                } else {
                    Value::Null
                }
            }
        };
        push_metered_value(&mut out, val, held)?;
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn eval_value_nav(
    call: &WindowCall,
    frame: &WindowFrame,
    rows: &[Vec<Value>],
    o_keys: &[Vec<Value>],
    peer_groups: &[(usize, usize)],
    row_peer: &[usize],
    non_null: NonNullRange,
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let m = rows.len();
    let mut vals_held = Reservation::new(env.rc);
    let mut vals = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let v = expr::eval_row(&call.args[0], row, &[], env)?;
        push_metered_value(&mut vals, v, &mut vals_held)?;
    }
    let mut out = Vec::new();
    for i in 0..m {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let Some((fs, fe)) = frame_bounds(
            frame,
            i,
            rows,
            o_keys,
            &call.over.order_by,
            peer_groups,
            row_peer,
            non_null,
            env,
        )?
        else {
            push_metered_value(&mut out, Value::Null, held)?;
            continue;
        };
        let v = match call.func {
            WindowFunc::FirstValue => vals[fs].clone(),
            WindowFunc::LastValue => vals[fe].clone(),
            WindowFunc::NthValue => eval_nth_value(&call.args[1], &rows[i], &vals, fs, fe, env)?,
            _ => unreachable!(),
        };
        push_metered_value(&mut out, v, held)?;
    }
    Ok(out)
}

fn eval_nth_value(
    arg: &TypedExpr,
    row: &[Value],
    vals: &[Value],
    fs: usize,
    fe: usize,
    env: &Env<'_>,
) -> Result<Value> {
    let nv = expr::eval_row(arg, row, &[], env)?;
    if nv == Value::Null {
        return Ok(Value::Null);
    }
    let nth = nv.as_i64().ok_or_else(|| Error::InvalidQuery {
        message: "NTH_VALUE argument must be an integer".to_owned(),
    })?;
    if nth <= 0 {
        return Err(Error::InvalidQuery {
            message: "argument of nth_value must be greater than zero".to_owned(),
        });
    }
    let idx = fs.saturating_add((nth as usize) - 1);
    Ok(if idx <= fe {
        vals[idx].clone()
    } else {
        Value::Null
    })
}

fn eval_agg_arg(call: &WindowCall, row: &[Value], env: &Env<'_>) -> Result<Option<Value>> {
    let passed = match &call.filter {
        Some(flt) => expr::eval_row(flt, row, &[], env)? == Value::Bool(true),
        None => true,
    };
    if !passed {
        return Ok(None);
    }
    if let Some(ae) = call.args.first() {
        Ok(Some(expr::eval_row(ae, row, &[], env)?))
    } else {
        Ok(Some(Value::Int64(1)))
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_agg(
    call: &WindowCall,
    agg_func: AggFunc,
    frame: &WindowFrame,
    rows: &[Vec<Value>],
    o_keys: &[Vec<Value>],
    peer_groups: &[(usize, usize)],
    row_peer: &[usize],
    non_null: NonNullRange,
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let m = rows.len();
    let input_ty = call.args.first().and_then(TypedExpr::data_type);
    let is_star = call.args.is_empty();
    let mut arg_held = Reservation::new(env.rc);
    let mut arg_vals = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let v = eval_agg_arg(call, row, env)?;
        let bytes = v
            .as_ref()
            .map_or(0, value_bytes)
            .saturating_add(std::mem::size_of::<Option<Value>>());
        arg_held.grow(bytes)?;
        arg_vals.push(v);
    }

    if matches!(frame.start, WindowFrameBound::UnboundedPreceding)
        && matches!(frame.end, WindowFrameBound::UnboundedFollowing)
    {
        return eval_agg_whole(agg_func, input_ty, is_star, &arg_vals, env, held);
    }
    if matches!(frame.start, WindowFrameBound::UnboundedPreceding)
        && matches!(frame.end, WindowFrameBound::CurrentRow)
    {
        return eval_agg_running(
            agg_func,
            input_ty,
            is_star,
            frame.units,
            &arg_vals,
            peer_groups,
            env,
            held,
        );
    }

    // Compute frame bounds once for sliding O(m) dispatch.
    let mut bounds_held = Reservation::new(env.rc);
    bounds_held.grow(m.saturating_mul(std::mem::size_of::<Option<(usize, usize)>>()))?;
    let mut bounds = Vec::new();
    let mut monotonic = true;
    let mut prev_s = 0usize;
    let mut prev_e = 0usize;
    let mut seen_non_empty = false;
    for i in 0..m {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let b = frame_bounds(
            frame,
            i,
            rows,
            o_keys,
            &call.over.order_by,
            peer_groups,
            row_peer,
            non_null,
            env,
        )?;
        if let Some((s, e)) = b {
            if seen_non_empty && (s < prev_s || e < prev_e) {
                monotonic = false;
            }
            prev_s = s;
            prev_e = e;
            seen_non_empty = true;
        }
        bounds.push(b);
    }

    if monotonic {
        if let Some(inv) = InvertibleAgg::try_new(agg_func, is_star, input_ty) {
            return eval_agg_sliding_invertible(inv, &arg_vals, &bounds, env, held);
        }
        if matches!(agg_func, AggFunc::Min | AggFunc::Max) {
            return eval_agg_sliding_extremum(
                agg_func == AggFunc::Max,
                &arg_vals,
                &bounds,
                env,
                held,
            );
        }
    }

    eval_agg_general(agg_func, input_ty, is_star, &arg_vals, &bounds, env, held)
}

fn eval_agg_whole(
    agg_func: AggFunc,
    input_ty: Option<rizzdb_core::DataType>,
    is_star: bool,
    arg_vals: &[Option<Value>],
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let mut agg_mem = Reservation::new(env.rc);
    let mut state = AggState::new(agg_func).with_input(input_ty);
    for (i, v) in arg_vals.iter().enumerate() {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        if let Some(val) = v {
            if is_star {
                state.push_star();
            } else {
                state.push(val.clone(), &mut agg_mem)?;
            }
        }
    }
    let res = state.finish()?;
    let per_row = value_bytes(&res).saturating_add(std::mem::size_of::<Value>());
    held.grow(per_row.saturating_mul(arg_vals.len()))?;
    Ok(vec![res; arg_vals.len()])
}

#[allow(clippy::too_many_arguments)]
fn eval_agg_running(
    agg_func: AggFunc,
    input_ty: Option<rizzdb_core::DataType>,
    is_star: bool,
    units: WindowFrameUnits,
    arg_vals: &[Option<Value>],
    peer_groups: &[(usize, usize)],
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let mut agg_mem = Reservation::new(env.rc);
    let mut state = AggState::new(agg_func).with_input(input_ty);
    let mut out = Vec::new();
    if units == WindowFrameUnits::Rows {
        for (i, v) in arg_vals.iter().enumerate() {
            if i.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            if let Some(val) = v {
                if is_star {
                    state.push_star();
                } else {
                    state.push(val.clone(), &mut agg_mem)?;
                }
            }
            push_metered_value(&mut out, state.clone().finish()?, held)?;
        }
    } else {
        for &(gs, ge) in peer_groups {
            env.rc.check_cancel()?;
            for v in arg_vals[gs..ge].iter().flatten() {
                if is_star {
                    state.push_star();
                } else {
                    state.push(v.clone(), &mut agg_mem)?;
                }
            }
            let snap = state.clone().finish()?;
            for _ in gs..ge {
                push_metered_value(&mut out, snap.clone(), held)?;
            }
        }
    }
    Ok(out)
}

fn eval_agg_sliding_invertible(
    mut inv: InvertibleAgg,
    arg_vals: &[Option<Value>],
    bounds: &[Option<(usize, usize)>],
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let mut cur_s = 0usize;
    let mut cur_e_excl = 0usize;
    let mut active = false;
    for (i, &b) in bounds.iter().enumerate() {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let Some((fs, fe)) = b else {
            while cur_s < cur_e_excl {
                inv.retract(arg_vals[cur_s].as_ref());
                cur_s += 1;
            }
            active = false;
            push_metered_value(&mut out, inv.finish()?, held)?;
            continue;
        };
        let target_e = fe + 1;
        if !active || fs >= cur_e_excl {
            while cur_s < cur_e_excl {
                inv.retract(arg_vals[cur_s].as_ref());
                cur_s += 1;
            }
            cur_s = fs;
            cur_e_excl = fs;
            active = true;
        }
        while cur_e_excl < target_e {
            inv.push(arg_vals[cur_e_excl].as_ref());
            cur_e_excl += 1;
        }
        while cur_s < fs {
            if cur_s < cur_e_excl {
                inv.retract(arg_vals[cur_s].as_ref());
            }
            cur_s += 1;
        }
        push_metered_value(&mut out, inv.finish()?, held)?;
    }
    Ok(out)
}

fn eval_agg_sliding_extremum(
    is_max: bool,
    arg_vals: &[Option<Value>],
    bounds: &[Option<(usize, usize)>],
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let mut dq = MonotonicDeque::new(is_max, env.rc);
    let mut out = Vec::new();
    let mut next_push = 0usize;
    for (i, &b) in bounds.iter().enumerate() {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let Some((fs, fe)) = b else {
            push_metered_value(&mut out, Value::Null, held)?;
            continue;
        };
        if next_push < fs {
            next_push = fs;
        }
        while next_push <= fe {
            dq.push(next_push, arg_vals[next_push].as_ref())?;
            next_push += 1;
        }
        dq.evict_before(fs);
        push_metered_value(&mut out, dq.current(), held)?;
    }
    Ok(out)
}

fn eval_agg_general(
    agg_func: AggFunc,
    input_ty: Option<rizzdb_core::DataType>,
    is_star: bool,
    arg_vals: &[Option<Value>],
    bounds: &[Option<(usize, usize)>],
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for (i, &b) in bounds.iter().enumerate() {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let mut state = AggState::new(agg_func).with_input(input_ty);
        let mut row_mem = Reservation::new(env.rc);
        if let Some((fs, fe)) = b {
            for v in arg_vals[fs..=fe].iter().flatten() {
                if is_star {
                    state.push_star();
                } else {
                    state.push(v.clone(), &mut row_mem)?;
                }
            }
        }
        push_metered_value(&mut out, state.finish()?, held)?;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Spilled single-partition streaming evaluation (O(1) / O(window) RAM)
// ---------------------------------------------------------------------------

/// Evaluates `call` over a spilled partition [`SpillFile`] (each record is
/// `[base_cols..., o_keys...]`), writing one `[result_val]` record per row into a returned
/// [`SpillFile`] in bounded memory.
pub(crate) fn eval_partition_spilled(
    call: &WindowCall,
    part_file: &SpillFile,
    base_width: usize,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<SpillFile> {
    let m = part_file.row_count() as usize;
    let has_order = !call.over.order_by.is_empty();
    let mut out_file = storage
        .create_spill_file()
        .ok_or_else(|| Error::InvalidQuery {
            message: "spill storage unavailable for window partition".to_owned(),
        })?;

    match call.func {
        WindowFunc::RowNumber
        | WindowFunc::Rank
        | WindowFunc::DenseRank
        | WindowFunc::PercentRank
        | WindowFunc::CumeDist
        | WindowFunc::Ntile => {
            eval_spilled_ranking(
                call,
                part_file,
                base_width,
                m,
                has_order,
                env,
                &mut out_file,
            )?;
        }
        WindowFunc::Lag | WindowFunc::Lead => {
            eval_spilled_lag_lead(call, part_file, base_width, m, env, &mut out_file)?;
        }
        WindowFunc::FirstValue | WindowFunc::LastValue | WindowFunc::NthValue => {
            let def = default_frame(has_order);
            let frame = call.over.frame.as_ref().unwrap_or(&def);
            eval_spilled_value_nav(
                call,
                frame,
                part_file,
                base_width,
                has_order,
                env,
                &mut out_file,
            )?;
        }
        WindowFunc::Agg(agg_func) => {
            let def = default_frame(has_order);
            let frame = call.over.frame.as_ref().unwrap_or(&def);
            eval_spilled_agg(
                call,
                agg_func,
                frame,
                part_file,
                base_width,
                has_order,
                env,
                &mut out_file,
            )?;
        }
    }
    out_file.finish_write()?;
    Ok(out_file)
}

fn eval_spilled_ranking(
    call: &WindowCall,
    part_file: &SpillFile,
    base_width: usize,
    m: usize,
    has_order: bool,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let mut reader = part_file.reader()?;
    let mut prev_ok: Option<Vec<Value>> = None;
    let mut peer_start = 0usize;
    let mut peer_id = 0usize;
    let mut peer_count = 0usize;
    let denom = (m.saturating_sub(1)) as f64;
    let mf = m as f64;
    let mut i = 0usize;

    while let Some(rec) = reader.next_row()? {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let base = &rec[..base_width];
        let okey = &rec[base_width..];
        let is_new_peer = if !has_order {
            i == 0
        } else {
            prev_ok.as_deref().is_none_or(|p| !keys_equal(p, okey))
        };
        if is_new_peer {
            if call.func == WindowFunc::CumeDist && peer_count > 0 {
                let r = (i as f64) / mf;
                let ratio = Value::float(r);
                for j in 0..peer_count {
                    if j.is_multiple_of(256) {
                        env.rc.check_cancel()?;
                    }
                    out.append_row(std::slice::from_ref(&ratio))?;
                }
            }
            peer_start = i;
            if i > 0 {
                peer_id += 1;
            }
            peer_count = 0;
            prev_ok = Some(okey.to_vec());
        }
        peer_count += 1;

        match call.func {
            WindowFunc::RowNumber => out.append_row(&[Value::Int64((i + 1) as i64)])?,
            WindowFunc::Rank => out.append_row(&[Value::Int64((peer_start + 1) as i64)])?,
            WindowFunc::DenseRank => out.append_row(&[Value::Int64((peer_id + 1) as i64)])?,
            WindowFunc::PercentRank => {
                let v = if m <= 1 {
                    0.0
                } else {
                    (peer_start as f64) / denom
                };
                out.append_row(&[Value::float(v)])?;
            }
            WindowFunc::CumeDist => {}
            WindowFunc::Ntile => {
                let v = eval_ntile_row(&call.args[0], base, i, m, env)?;
                out.append_row(&[v])?;
            }
            _ => unreachable!(),
        }
        i += 1;
    }
    if call.func == WindowFunc::CumeDist && peer_count > 0 {
        let r = (m as f64) / mf;
        let ratio = Value::float(r);
        for j in 0..peer_count {
            if j.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            out.append_row(std::slice::from_ref(&ratio))?;
        }
    }
    Ok(())
}

fn eval_spilled_lag_lead(
    call: &WindowCall,
    part_file: &SpillFile,
    base_width: usize,
    m: usize,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let raw_off = match call.args.get(1) {
        None => Some(1i64),
        Some(e) => const_signed_int_offset(e, env, "LAG/LEAD offset must be an integer")?
            .ok_or(Error::MemoryBudgetExceeded { used: m, budget: 0 })?,
    };
    let Some(raw) = raw_off else {
        return emit_repeated_value(&Value::Null, m, env, out);
    };

    let mut is_lead = call.func == WindowFunc::Lead;
    if raw < 0 {
        is_lead = !is_lead;
    }
    let off = usize::try_from(raw.unsigned_abs()).unwrap_or(m).min(m);
    if off == 0 {
        return eval_spilled_expr_stream(&call.args[0], part_file, base_width, env, out);
    }
    if off >= m {
        return eval_spilled_default_stream(call.args.get(2), part_file, base_width, env, out);
    }
    if !is_lead {
        eval_spilled_lag_stream(call, part_file, base_width, off, env, out)
    } else {
        eval_spilled_lead_stream(call, part_file, base_width, off, env, out)
    }
}

fn eval_spilled_expr_stream(
    expr_arg: &TypedExpr,
    part_file: &SpillFile,
    base_width: usize,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let mut reader = part_file.reader()?;
    let mut i = 0usize;
    while let Some(rec) = reader.next_row()? {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let v = expr::eval_row(expr_arg, &rec[..base_width], &[], env)?;
        out.append_row(&[v])?;
        i += 1;
    }
    Ok(())
}

fn eval_spilled_default_stream(
    def_expr: Option<&TypedExpr>,
    part_file: &SpillFile,
    base_width: usize,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let Some(def_e) = def_expr else {
        return emit_repeated_value(&Value::Null, part_file.row_count() as usize, env, out);
    };
    eval_spilled_expr_stream(def_e, part_file, base_width, env, out)
}

fn eval_spilled_lag_stream(
    call: &WindowCall,
    part_file: &SpillFile,
    base_width: usize,
    off: usize,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    // Two-reader streaming LAG cursor in O(1) RAM: `lag_reader` starts at row 0 and advances
    // in lockstep with `reader` once `i >= off`.
    let mut reader = part_file.reader()?;
    let mut lag_reader = part_file.reader()?;
    let mut i = 0usize;
    while let Some(rec) = reader.next_row()? {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let base = &rec[..base_width];
        let v = if i >= off {
            match lag_reader.next_row()? {
                Some(target) => expr::eval_row(&call.args[0], &target[..base_width], &[], env)?,
                None => Value::Null,
            }
        } else if let Some(def_e) = call.args.get(2) {
            expr::eval_row(def_e, base, &[], env)?
        } else {
            Value::Null
        };
        out.append_row(&[v])?;
        i += 1;
    }
    Ok(())
}

fn eval_spilled_lead_stream(
    call: &WindowCall,
    part_file: &SpillFile,
    base_width: usize,
    off: usize,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let mut reader = part_file.reader()?;
    let mut ahead = part_file.reader()?;
    for step in 0..off {
        if step.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        if ahead.next_row()?.is_none() {
            break;
        }
    }
    let mut i = 0usize;
    while let Some(rec) = reader.next_row()? {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let base = &rec[..base_width];
        let v = if let Some(target_rec) = ahead.next_row()? {
            expr::eval_row(&call.args[0], &target_rec[..base_width], &[], env)?
        } else if let Some(def_e) = call.args.get(2) {
            expr::eval_row(def_e, base, &[], env)?
        } else {
            Value::Null
        };
        out.append_row(&[v])?;
        i += 1;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn eval_spilled_value_nav(
    call: &WindowCall,
    frame: &WindowFrame,
    part_file: &SpillFile,
    base_width: usize,
    has_order: bool,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let mut reader = part_file.reader()?;
    let m = part_file.row_count() as usize;
    if call.func == WindowFunc::FirstValue
        && matches!(frame.start, WindowFrameBound::UnboundedPreceding)
    {
        let empty_prefix = match &frame.end {
            WindowFrameBound::UnboundedFollowing | WindowFrameBound::CurrentRow => Some(0usize),
            WindowFrameBound::Following(off_e) if frame.units == WindowFrameUnits::Rows => {
                const_nonneg_int_offset(off_e, env)?.map(|_| 0usize)
            }
            WindowFrameBound::Preceding(off_e) if frame.units == WindowFrameUnits::Rows => {
                const_nonneg_int_offset(off_e, env)?.map(|k| k.min(m))
            }
            _ => None,
        };
        if let Some(empty_prefix) = empty_prefix {
            let first = match reader.next_row()? {
                Some(rec) => expr::eval_row(&call.args[0], &rec[..base_width], &[], env)?,
                None => return Ok(()),
            };
            emit_repeated_value(&Value::Null, empty_prefix, env, out)?;
            return emit_repeated_value(&first, m.saturating_sub(empty_prefix), env, out);
        }
    }
    if call.func == WindowFunc::LastValue
        && matches!(frame.end, WindowFrameBound::UnboundedFollowing)
    {
        let empty_suffix = match &frame.start {
            WindowFrameBound::UnboundedPreceding | WindowFrameBound::CurrentRow => Some(0usize),
            WindowFrameBound::Preceding(off_e) if frame.units == WindowFrameUnits::Rows => {
                const_nonneg_int_offset(off_e, env)?.map(|_| 0usize)
            }
            WindowFrameBound::Following(off_e) if frame.units == WindowFrameUnits::Rows => {
                const_nonneg_int_offset(off_e, env)?.map(|k| k.min(m))
            }
            _ => None,
        };
        if let Some(empty_suffix) = empty_suffix {
            let mut last = Value::Null;
            let mut i = 0usize;
            while let Some(rec) = reader.next_row()? {
                if i.is_multiple_of(256) {
                    env.rc.check_cancel()?;
                }
                last = expr::eval_row(&call.args[0], &rec[..base_width], &[], env)?;
                i += 1;
            }
            emit_repeated_value(&last, m.saturating_sub(empty_suffix), env, out)?;
            return emit_repeated_value(&Value::Null, empty_suffix, env, out);
        }
    }
    if call.func == WindowFunc::LastValue
        && matches!(frame.end, WindowFrameBound::CurrentRow)
        && matches!(
            frame.start,
            WindowFrameBound::UnboundedPreceding
                | WindowFrameBound::CurrentRow
                | WindowFrameBound::Preceding(_)
        )
    {
        return eval_spilled_last_value_current(
            call,
            frame,
            &mut reader,
            base_width,
            has_order,
            env,
            out,
        );
    }
    if call.func == WindowFunc::NthValue
        && matches!(frame.start, WindowFrameBound::UnboundedPreceding)
        && matches!(
            frame.end,
            WindowFrameBound::UnboundedFollowing | WindowFrameBound::CurrentRow
        )
    {
        return eval_spilled_nth_value(
            call,
            frame,
            &mut reader,
            base_width,
            m,
            has_order,
            env,
            out,
        );
    }
    Err(Error::MemoryBudgetExceeded { used: m, budget: 0 })
}

fn emit_repeated_value(
    val: &Value,
    count: usize,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    for i in 0..count {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        out.append_row(std::slice::from_ref(val))?;
    }
    Ok(())
}

/// Streams a spilled partition grouped by equal `ORDER BY` peer keys, invoking
/// `on_row(state, idx, base)` for each row and `on_peer_end(state, end_excl, peer_count)` at the
/// end of every peer group.
fn for_each_peer_group<S>(
    reader: &mut rizzdb_txn::SpillReader,
    base_width: usize,
    has_order: bool,
    env: &Env<'_>,
    state: &mut S,
    mut on_row: impl FnMut(&mut S, usize, &[Value]) -> Result<()>,
    mut on_peer_end: impl FnMut(&S, usize, usize) -> Result<()>,
) -> Result<()> {
    let mut prev_ok: Option<Vec<Value>> = None;
    let mut peer_count = 0usize;
    let mut i = 0usize;
    while let Some(rec) = reader.next_row()? {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let okey = &rec[base_width..];
        let new_peer = has_order && prev_ok.as_deref().is_some_and(|p| !keys_equal(p, okey));
        if new_peer && peer_count > 0 {
            on_peer_end(state, i, peer_count)?;
            peer_count = 0;
        }
        if prev_ok.is_none() || new_peer {
            prev_ok = Some(okey.to_vec());
        }
        on_row(state, i, &rec[..base_width])?;
        peer_count += 1;
        i += 1;
    }
    if peer_count > 0 {
        on_peer_end(state, i, peer_count)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn eval_spilled_last_value_current(
    call: &WindowCall,
    frame: &WindowFrame,
    reader: &mut rizzdb_txn::SpillReader,
    base_width: usize,
    has_order: bool,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let validate_start = |base: &[Value]| -> Result<()> {
        if let WindowFrameBound::Preceding(off_e) = &frame.start {
            match frame.units {
                WindowFrameUnits::Rows | WindowFrameUnits::Groups => {
                    let _ = eval_nonneg_int_offset(off_e, base, env)?;
                }
                WindowFrameUnits::Range => {
                    let _ = eval_range_offset(off_e, base, env)?;
                }
            }
        }
        Ok(())
    };
    if frame.units == WindowFrameUnits::Rows {
        let mut i = 0usize;
        while let Some(rec) = reader.next_row()? {
            if i.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            let base = &rec[..base_width];
            validate_start(base)?;
            let v = expr::eval_row(&call.args[0], base, &[], env)?;
            out.append_row(&[v])?;
            i += 1;
        }
        return Ok(());
    }
    let mut peer_last = Value::Null;
    for_each_peer_group(
        reader,
        base_width,
        has_order,
        env,
        &mut peer_last,
        |last, _i, base| {
            validate_start(base)?;
            *last = expr::eval_row(&call.args[0], base, &[], env)?;
            Ok(())
        },
        |last, _end, count| emit_repeated_value(last, count, env, out),
    )
}

#[allow(clippy::too_many_arguments)]
fn eval_spilled_nth_value(
    call: &WindowCall,
    frame: &WindowFrame,
    reader: &mut rizzdb_txn::SpillReader,
    base_width: usize,
    m: usize,
    has_order: bool,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let nth_opt =
        const_signed_int_offset(&call.args[1], env, "NTH_VALUE argument must be an integer")?
            .ok_or(Error::MemoryBudgetExceeded { used: m, budget: 0 })?;
    let Some(nth) = nth_opt else {
        return emit_repeated_value(&Value::Null, m, env, out);
    };
    if nth <= 0 {
        return Err(Error::InvalidQuery {
            message: "argument of nth_value must be greater than zero".to_owned(),
        });
    }
    let target_idx = usize::try_from(nth - 1).unwrap_or(usize::MAX);
    let mut nth_val = Value::Null;
    if matches!(frame.end, WindowFrameBound::UnboundedFollowing) {
        if target_idx < m {
            let mut i = 0usize;
            while let Some(rec) = reader.next_row()? {
                if i.is_multiple_of(256) {
                    env.rc.check_cancel()?;
                }
                if i == target_idx {
                    nth_val = expr::eval_row(&call.args[0], &rec[..base_width], &[], env)?;
                    break;
                }
                i += 1;
            }
        }
        return emit_repeated_value(&nth_val, m, env, out);
    }
    if frame.units == WindowFrameUnits::Rows {
        let mut i = 0usize;
        while let Some(rec) = reader.next_row()? {
            if i.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            if i == target_idx {
                nth_val = expr::eval_row(&call.args[0], &rec[..base_width], &[], env)?;
            }
            let emit = if i >= target_idx {
                &nth_val
            } else {
                &Value::Null
            };
            out.append_row(std::slice::from_ref(emit))?;
            i += 1;
        }
        return Ok(());
    }
    for_each_peer_group(
        reader,
        base_width,
        has_order,
        env,
        &mut nth_val,
        |val, i, base| {
            if i == target_idx {
                *val = expr::eval_row(&call.args[0], base, &[], env)?;
            }
            Ok(())
        },
        |val, end_excl, count| {
            let emit = if target_idx < end_excl {
                val
            } else {
                &Value::Null
            };
            emit_repeated_value(emit, count, env, out)
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn eval_spilled_agg(
    call: &WindowCall,
    agg_func: AggFunc,
    frame: &WindowFrame,
    part_file: &SpillFile,
    base_width: usize,
    has_order: bool,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let input_ty = call.args.first().and_then(TypedExpr::data_type);
    let is_star = call.args.is_empty();
    let m = part_file.row_count() as usize;

    // 1. Whole-partition O(1)-RAM pass.
    if matches!(frame.start, WindowFrameBound::UnboundedPreceding)
        && matches!(frame.end, WindowFrameBound::UnboundedFollowing)
    {
        return eval_spilled_agg_whole(
            call, agg_func, input_ty, is_star, part_file, base_width, m, env, out,
        );
    }

    // 2. Running-prefix O(1)-RAM pass (`UNBOUNDED PRECEDING .. CURRENT ROW`).
    if matches!(frame.start, WindowFrameBound::UnboundedPreceding)
        && matches!(frame.end, WindowFrameBound::CurrentRow)
    {
        return eval_spilled_agg_running(
            call,
            agg_func,
            input_ty,
            is_star,
            frame.units,
            part_file,
            base_width,
            has_order,
            env,
            out,
        );
    }

    // 3. Sliding `ROWS BETWEEN N PRECEDING AND M FOLLOWING` via 2-pointer `SpillReader`s.
    if frame.units == WindowFrameUnits::Rows {
        let pre = match &frame.start {
            WindowFrameBound::CurrentRow => Some(0usize),
            WindowFrameBound::Preceding(e) => const_nonneg_int_offset(e, env)?,
            _ => None,
        };
        let fol = match &frame.end {
            WindowFrameBound::CurrentRow => Some(0usize),
            WindowFrameBound::Following(e) => const_nonneg_int_offset(e, env)?,
            _ => None,
        };
        if let (Some(n_pre), Some(n_fol)) = (pre, fol) {
            let is_volatile = call.args.iter().any(TypedExpr::is_volatile)
                || call.filter.as_ref().is_some_and(TypedExpr::is_volatile);
            if !is_volatile && let Some(inv) = InvertibleAgg::try_new(agg_func, is_star, input_ty) {
                return eval_spilled_sliding_rows_inv(
                    call, inv, part_file, base_width, m, n_pre, n_fol, env, out,
                );
            }
            if matches!(agg_func, AggFunc::Min | AggFunc::Max) {
                return eval_spilled_sliding_rows_ext(
                    call,
                    agg_func == AggFunc::Max,
                    part_file,
                    base_width,
                    m,
                    n_pre,
                    n_fol,
                    env,
                    out,
                );
            }
            return eval_spilled_sliding_rows_ring(
                call, agg_func, is_star, input_ty, part_file, base_width, m, n_pre, n_fol, env, out,
            );
        }
    }

    Err(Error::MemoryBudgetExceeded { used: m, budget: 0 })
}

#[allow(clippy::too_many_arguments)]
fn eval_spilled_agg_whole(
    call: &WindowCall,
    agg_func: AggFunc,
    input_ty: Option<rizzdb_core::DataType>,
    is_star: bool,
    part_file: &SpillFile,
    base_width: usize,
    m: usize,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let mut agg_mem = Reservation::new(env.rc);
    let mut state = AggState::new(agg_func).with_input(input_ty);
    let mut reader = part_file.reader()?;
    let mut i = 0usize;
    while let Some(rec) = reader.next_row()? {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        if let Some(v) = eval_agg_arg(call, &rec[..base_width], env)? {
            if is_star {
                state.push_star();
            } else {
                state.push(v, &mut agg_mem)?;
            }
        }
        i += 1;
    }
    let res = state.finish()?;
    emit_repeated_value(&res, m, env, out)
}

#[allow(clippy::too_many_arguments)]
fn eval_spilled_agg_running(
    call: &WindowCall,
    agg_func: AggFunc,
    input_ty: Option<rizzdb_core::DataType>,
    is_star: bool,
    units: WindowFrameUnits,
    part_file: &SpillFile,
    base_width: usize,
    has_order: bool,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let mut agg_mem = Reservation::new(env.rc);
    let mut state = AggState::new(agg_func).with_input(input_ty);
    let mut reader = part_file.reader()?;
    if units == WindowFrameUnits::Rows {
        let mut i = 0usize;
        while let Some(rec) = reader.next_row()? {
            if i.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            if let Some(v) = eval_agg_arg(call, &rec[..base_width], env)? {
                if is_star {
                    state.push_star();
                } else {
                    state.push(v, &mut agg_mem)?;
                }
            }
            let snap = state.clone().finish()?;
            out.append_row(&[snap])?;
            i += 1;
        }
        return Ok(());
    }
    for_each_peer_group(
        &mut reader,
        base_width,
        has_order,
        env,
        &mut state,
        |st, _i, base| {
            if let Some(v) = eval_agg_arg(call, base, env)? {
                if is_star {
                    st.push_star();
                } else {
                    st.push(v, &mut agg_mem)?;
                }
            }
            Ok(())
        },
        |st, _end, count| {
            let snap = st.clone().finish()?;
            emit_repeated_value(&snap, count, env, out)
        },
    )
}

/// Evaluates any non-invertible aggregate (e.g. `Decimal`/`Float64` `SUM`/`AVG`) over a bounded
/// `ROWS BETWEEN n_pre PRECEDING AND n_fol FOLLOWING` frame on a spilled partition using a
/// bounded ring buffer of size `n_pre + n_fol + 1`.
#[allow(clippy::too_many_arguments)]
fn eval_spilled_sliding_rows_ring(
    call: &WindowCall,
    agg_func: AggFunc,
    is_star: bool,
    input_ty: Option<rizzdb_core::DataType>,
    part_file: &SpillFile,
    base_width: usize,
    m: usize,
    n_pre: usize,
    n_fol: usize,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let mut head = part_file.reader()?;
    let mut head_idx = 0usize;
    let mut ring: VecDeque<(usize, Option<Value>)> = VecDeque::new();
    let mut held = Reservation::new(env.rc);
    for i in 0..m {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let lo = i.saturating_sub(n_pre);
        let hi = i.saturating_add(n_fol).saturating_add(1).min(m);
        while head_idx < hi {
            if head_idx.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            let Some(rec) = head.next_row()? else {
                break;
            };
            let val = eval_agg_arg(call, &rec[..base_width], env)?;
            let b = val
                .as_ref()
                .map_or(0, rizzdb_core::query_memory::value_bytes)
                .saturating_add(24);
            held.grow(b)?;
            ring.push_back((head_idx, val));
            head_idx += 1;
        }
        while ring.front().is_some_and(|(idx, _)| *idx < lo) {
            if let Some((_, old)) = ring.pop_front() {
                let b = old
                    .as_ref()
                    .map_or(0, rizzdb_core::query_memory::value_bytes)
                    .saturating_add(24);
                held.shrink(b);
            }
        }
        let mut agg_mem = Reservation::new(env.rc);
        let mut state = AggState::new(agg_func).with_input(input_ty);
        for (_, v) in &ring {
            if let Some(val) = v {
                if is_star {
                    state.push_star();
                } else {
                    state.push(val.clone(), &mut agg_mem)?;
                }
            }
        }
        out.append_row(&[state.finish()?])?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn eval_spilled_sliding_rows_inv(
    call: &WindowCall,
    mut inv: InvertibleAgg,
    part_file: &SpillFile,
    base_width: usize,
    m: usize,
    n_pre: usize,
    n_fol: usize,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let mut tail = part_file.reader()?;
    let mut head = part_file.reader()?;
    let mut head_idx = 0usize;
    let mut tail_idx = 0usize;
    for i in 0..m {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let target_end = i.saturating_add(n_fol).min(m.saturating_sub(1));
        let target_start = i.saturating_sub(n_pre);
        while head_idx <= target_end {
            if head_idx.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            if let Some(rec) = head.next_row()? {
                let v = eval_agg_arg(call, &rec[..base_width], env)?;
                inv.push(v.as_ref());
            }
            head_idx += 1;
        }
        while tail_idx < target_start {
            if tail_idx.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            if let Some(rec) = tail.next_row()? {
                let v = eval_agg_arg(call, &rec[..base_width], env)?;
                inv.retract(v.as_ref());
            }
            tail_idx += 1;
        }
        let res = inv.finish()?;
        out.append_row(&[res])?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn eval_spilled_sliding_rows_ext(
    call: &WindowCall,
    is_max: bool,
    part_file: &SpillFile,
    base_width: usize,
    m: usize,
    n_pre: usize,
    n_fol: usize,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    let mut dq = MonotonicDeque::new(is_max, env.rc);
    let mut head = part_file.reader()?;
    let mut head_idx = 0usize;
    for i in 0..m {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let target_end = i.saturating_add(n_fol).min(m.saturating_sub(1));
        let target_start = i.saturating_sub(n_pre);
        while head_idx <= target_end {
            if head_idx.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            if let Some(rec) = head.next_row()? {
                let v = eval_agg_arg(call, &rec[..base_width], env)?;
                dq.push(head_idx, v.as_ref())?;
            }
            head_idx += 1;
        }
        dq.evict_before(target_start);
        out.append_row(&[dq.current()])?;
    }
    Ok(())
}
