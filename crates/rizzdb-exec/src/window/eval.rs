//! Single-partition in-memory window evaluators, decomposed by function family for low
//! complexity and $O(m)$ sliding execution.

use rizzdb_core::ast::AggFunc;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::value_bytes;
use rizzdb_core::{Error, Result, Value};
use rizzdb_sql::{TypedExpr, WindowFrame, WindowFrameBound, WindowFrameUnits, WindowFunc};

use crate::agg::AggState;
use crate::expr::{self, Env};

use super::WindowCall;
use super::frame::{NonNullRange, compute_peer_groups, default_frame, frame_bounds};
use super::sliding::{InvertibleAgg, MonotonicDeque};

fn soft_grow(held: &mut Reservation<'_>, bytes: usize) -> Result<()> {
    if bytes == 0 || held.try_grow(bytes)? {
        Ok(())
    } else {
        Err(Error::MemoryBudgetExceeded {
            used: held.bytes().saturating_add(bytes),
            budget: held.bytes(),
        })
    }
}

struct SoftCharge<'a, 'b>(&'a mut Reservation<'b>);

impl crate::agg::Charge for SoftCharge<'_, '_> {
    fn metered(&self) -> bool {
        self.0.resources().metered()
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        soft_grow(self.0, bytes)
    }
}

/// Evaluates `call` over one contiguous in-memory sorted partition, writing outputs into `out`
/// and charging newly allocated value bytes to `held` using soft (non-latching) reservations so
/// the caller can fall back to `eval_partition_spilled` on `MemoryBudgetExceeded`.
pub(crate) fn eval_partition_in_mem(
    call: &WindowCall,
    rows: &[Vec<Value>],
    o_keys: &[Vec<Value>],
    env: &Env<'_>,
    held: &mut Reservation<'_>,
) -> Result<Vec<Value>> {
    let m = rows.len();
    let has_order = !call.over.order_by.is_empty();
    let mut peer_held = Reservation::new(env.rc);
    if env.rc.metered() {
        let est = m
            .saturating_mul(std::mem::size_of::<usize>())
            .saturating_add(m.saturating_mul(std::mem::size_of::<(usize, usize)>()));
        soft_grow(&mut peer_held, est)?;
    }
    let (peer_groups, row_peer) = compute_peer_groups(o_keys, has_order);
    let actual_peer_bytes = row_peer
        .len()
        .saturating_mul(std::mem::size_of::<usize>())
        .saturating_add(
            peer_groups
                .len()
                .saturating_mul(std::mem::size_of::<(usize, usize)>()),
        );
    if peer_held.bytes() > actual_peer_bytes {
        peer_held.shrink(peer_held.bytes() - actual_peer_bytes);
    }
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
    soft_grow(
        held,
        value_bytes(&val).saturating_add(std::mem::size_of::<Value>()),
    )?;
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
    soft_grow(held, m.saturating_mul(std::mem::size_of::<Value>()))?;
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

pub(super) fn eval_ntile_row(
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
    let volatile = call.args[0].is_volatile();
    let mut cache_held = Reservation::new(env.rc);
    let mut cache: Vec<Option<Value>> = if !volatile && m > 0 {
        if env.rc.metered() {
            soft_grow(
                &mut cache_held,
                m.saturating_mul(std::mem::size_of::<Option<Value>>()),
            )?;
        }
        vec![None; m]
    } else {
        Vec::new()
    };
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
        let target = match call.func {
            WindowFunc::FirstValue => Some(fs),
            WindowFunc::LastValue => Some(fe),
            WindowFunc::NthValue => eval_nth_target(&call.args[1], &rows[i], fs, fe, env)?,
            _ => unreachable!(),
        };
        let v = match target {
            None => Value::Null,
            Some(idx) if volatile => expr::eval_row(&call.args[0], &rows[idx], &[], env)?,
            Some(idx) => {
                if let Some(cached) = &cache[idx] {
                    cached.clone()
                } else {
                    let val = expr::eval_row(&call.args[0], &rows[idx], &[], env)?;
                    if env.rc.metered() {
                        soft_grow(&mut cache_held, value_bytes(&val))?;
                    }
                    cache[idx] = Some(val.clone());
                    val
                }
            }
        };
        push_metered_value(&mut out, v, held)?;
    }
    Ok(out)
}

fn eval_nth_target(
    arg: &TypedExpr,
    row: &[Value],
    fs: usize,
    fe: usize,
    env: &Env<'_>,
) -> Result<Option<usize>> {
    let nv = expr::eval_row(arg, row, &[], env)?;
    if nv == Value::Null {
        return Ok(None);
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
    Ok((idx <= fe).then_some(idx))
}

pub(super) fn eval_agg_arg(
    call: &WindowCall,
    row: &[Value],
    env: &Env<'_>,
) -> Result<Option<Value>> {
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
        soft_grow(&mut arg_held, bytes)?;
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
    soft_grow(
        &mut bounds_held,
        m.saturating_mul(std::mem::size_of::<Option<(usize, usize)>>()),
    )?;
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
    let mut agg_charge = SoftCharge(&mut agg_mem);
    let mut state = AggState::new(agg_func).with_input(input_ty);
    for (i, v) in arg_vals.iter().enumerate() {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        if let Some(val) = v {
            if is_star {
                state.push_star();
            } else {
                state.push(val.clone(), &mut agg_charge)?;
            }
        }
    }
    let res = state.finish()?;
    let per_row = value_bytes(&res).saturating_add(std::mem::size_of::<Value>());
    soft_grow(held, per_row.saturating_mul(arg_vals.len()))?;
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
    let mut agg_charge = SoftCharge(&mut agg_mem);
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
                    state.push(val.clone(), &mut agg_charge)?;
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
                    state.push(v.clone(), &mut agg_charge)?;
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
    let mut dq = MonotonicDeque::new_soft(is_max, env.rc);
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
        let mut row_charge = SoftCharge(&mut row_mem);
        if let Some((fs, fe)) = b {
            for v in arg_vals[fs..=fe].iter().flatten() {
                if is_star {
                    state.push_star();
                } else {
                    state.push(v.clone(), &mut row_charge)?;
                }
            }
        }
        push_metered_value(&mut out, state.finish()?, held)?;
    }
    Ok(out)
}
