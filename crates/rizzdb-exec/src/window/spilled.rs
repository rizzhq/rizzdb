//! Spilled single-partition streaming window evaluators ($O(1)$ / $O(\text{window})$ RAM),
//! operating over external [`SpillFile`] partitions.

use std::collections::VecDeque;

use rizzdb_core::ast::AggFunc;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::{Error, Result, Value};
use rizzdb_sql::{TypedExpr, WindowFrame, WindowFrameBound, WindowFrameUnits, WindowFunc};
use rizzdb_txn::SpillFile;

use crate::agg::AggState;
use crate::expr::{self, Env};
use crate::storage::Storage;

use super::WindowCall;
use super::eval::{eval_agg_arg, eval_ntile_row};
use super::frame::{
    const_nonneg_int_offset, const_signed_int_offset, default_frame, eval_nonneg_int_offset,
    eval_range_offset, has_column_ref, keys_equal, validate_range_key_offset,
};
use super::sliding::{InvertibleAgg, MonotonicDeque};
use super::spilled_frames::{try_eval_spilled_agg_general, try_eval_spilled_value_nav_general};

fn bound_is_const(b: &WindowFrameBound) -> bool {
    match b {
        WindowFrameBound::UnboundedPreceding
        | WindowFrameBound::CurrentRow
        | WindowFrameBound::UnboundedFollowing => true,
        WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e) => {
            !e.is_volatile() && !has_column_ref(e)
        }
    }
}

/// Returns `true` when [`eval_partition_spilled`] can evaluate `call` without requiring
/// in-memory random access (all frame bounds and navigation offsets are constant).
pub(super) fn supports_spilled_eval(call: &WindowCall) -> bool {
    let has_order = !call.over.order_by.is_empty();
    let def = default_frame(has_order);
    let frame = call.over.frame.as_ref().unwrap_or(&def);
    let frame_const = bound_is_const(&frame.start) && bound_is_const(&frame.end);
    match call.func {
        WindowFunc::RowNumber
        | WindowFunc::Rank
        | WindowFunc::DenseRank
        | WindowFunc::PercentRank
        | WindowFunc::CumeDist
        | WindowFunc::Ntile => true,
        WindowFunc::Lag | WindowFunc::Lead => call
            .args
            .get(1)
            .is_none_or(|e| !e.is_volatile() && !has_column_ref(e)),
        WindowFunc::FirstValue | WindowFunc::LastValue => frame_const,
        WindowFunc::NthValue => {
            frame_const
                && call
                    .args
                    .get(1)
                    .is_some_and(|e| !e.is_volatile() && !has_column_ref(e))
        }
        WindowFunc::Agg(_) => frame_const,
    }
}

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
            kind: rizzdb_core::QueryErrorKind::Syntax,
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
            .ok_or(spilled_window_budget_err(m, env))?,
    };
    let Some(raw) = raw_off else {
        return emit_repeated_value(&Value::Null, m, env, out);
    };

    let (is_lead, off) =
        super::frame::normalize_lag_lead_offset(raw, call.func == WindowFunc::Lead, m);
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
            let emit_n = m.saturating_sub(empty_prefix);
            emit_repeated_value(&Value::Null, empty_prefix, env, out)?;
            if emit_n == 0 {
                return Ok(());
            }
            let Some(rec) = reader.next_row()? else {
                return Ok(());
            };
            return emit_spilled_target(&call.args[0], &rec[..base_width], emit_n, env, out);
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
            let emit_n = m.saturating_sub(empty_suffix);
            if emit_n == 0 {
                return emit_repeated_value(&Value::Null, empty_suffix, env, out);
            }
            let mut last_rec: Option<Vec<Value>> = None;
            let mut i = 0usize;
            while let Some(rec) = reader.next_row()? {
                if i.is_multiple_of(256) {
                    env.rc.check_cancel()?;
                }
                last_rec = Some(rec);
                i += 1;
            }
            if let Some(rec) = last_rec {
                emit_spilled_target(&call.args[0], &rec[..base_width], emit_n, env, out)?;
            }
            return emit_repeated_value(&Value::Null, empty_suffix, env, out);
        }
    }
    if call.func == WindowFunc::FirstValue
        && matches!(frame.start, WindowFrameBound::CurrentRow)
        && matches!(frame.end, WindowFrameBound::UnboundedFollowing)
    {
        if frame.units == WindowFrameUnits::Rows {
            return eval_spilled_expr_stream(&call.args[0], part_file, base_width, env, out);
        }
        let mut prev_ok: Option<Vec<Value>> = None;
        let mut peer_first_base: Option<Vec<Value>> = None;
        let mut peer_count = 0usize;
        let mut i = 0usize;
        while let Some(rec) = reader.next_row()? {
            if i.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            let okey = &rec[base_width..];
            let new_peer = has_order && prev_ok.as_deref().is_some_and(|p| !keys_equal(p, okey));
            if new_peer && peer_count > 0 {
                if let Some(ref base) = peer_first_base {
                    emit_spilled_target(&call.args[0], base, peer_count, env, out)?;
                }
                peer_count = 0;
            }
            if prev_ok.is_none() || new_peer {
                prev_ok = Some(okey.to_vec());
                peer_first_base = Some(rec[..base_width].to_vec());
            }
            peer_count += 1;
            i += 1;
        }
        if peer_count > 0
            && let Some(ref base) = peer_first_base
        {
            emit_spilled_target(&call.args[0], base, peer_count, env, out)?;
        }
        return Ok(());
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
    if try_eval_spilled_value_nav_general(call, frame, part_file, base_width, has_order, env, out)?
    {
        return Ok(());
    }
    Err(spilled_window_budget_err(m, env))
}

fn spilled_window_budget_err(m: usize, env: &Env<'_>) -> Error {
    let budget = env.rc.remaining_bytes().unwrap_or(0);
    Error::MemoryBudgetExceeded {
        used: m.max(budget.saturating_add(1)),
        budget,
    }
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

/// Evaluates `arg` on `target_base` and emits `count` rows to `out`, matching in-memory window
/// navigation semantics: volatile expressions run once per emitted row, while pure expressions
/// run once and repeat the cached value.
fn emit_spilled_target(
    arg: &TypedExpr,
    target_base: &[Value],
    count: usize,
    env: &Env<'_>,
    out: &mut SpillFile,
) -> Result<()> {
    if count == 0 {
        return Ok(());
    }
    if arg.is_volatile() {
        for j in 0..count {
            if j.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            let v = expr::eval_row(arg, target_base, &[], env)?;
            out.append_row(&[v])?;
        }
        Ok(())
    } else {
        let v = expr::eval_row(arg, target_base, &[], env)?;
        emit_repeated_value(&v, count, env, out)
    }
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
    let validate_start = |base: &[Value], okey: &[Value]| -> Result<()> {
        if let WindowFrameBound::Preceding(off_e) = &frame.start {
            match frame.units {
                WindowFrameUnits::Rows | WindowFrameUnits::Groups => {
                    let _ = eval_nonneg_int_offset(off_e, base, env)?;
                }
                WindowFrameUnits::Range => {
                    let off = eval_range_offset(off_e, base, env)?;
                    if let Some(key) = okey.first() {
                        validate_range_key_offset(key, &off)?;
                    }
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
            let okey = &rec[base_width..];
            validate_start(base, okey)?;
            let v = expr::eval_row(&call.args[0], base, &[], env)?;
            out.append_row(&[v])?;
            i += 1;
        }
        return Ok(());
    }
    let mut prev_ok: Option<Vec<Value>> = None;
    let mut peer_last_base: Option<Vec<Value>> = None;
    let mut peer_count = 0usize;
    let mut i = 0usize;
    while let Some(rec) = reader.next_row()? {
        if i.is_multiple_of(256) {
            env.rc.check_cancel()?;
        }
        let base = &rec[..base_width];
        let okey = &rec[base_width..];
        let new_peer = has_order && prev_ok.as_deref().is_some_and(|p| !keys_equal(p, okey));
        if new_peer && peer_count > 0 {
            if let Some(ref last_base) = peer_last_base {
                emit_spilled_target(&call.args[0], last_base, peer_count, env, out)?;
            }
            peer_count = 0;
        }
        if prev_ok.is_none() || new_peer {
            prev_ok = Some(okey.to_vec());
        }
        validate_start(base, okey)?;
        // Evaluate `call.args[0]` only on the peer group's final row to match in-memory
        // `eval_value_nav` lazy evaluation and volatile per-row semantics.
        peer_last_base = Some(base.to_vec());
        peer_count += 1;
        i += 1;
    }
    if peer_count > 0
        && let Some(ref last_base) = peer_last_base
    {
        emit_spilled_target(&call.args[0], last_base, peer_count, env, out)?;
    }
    Ok(())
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
            .ok_or(spilled_window_budget_err(m, env))?;
    let Some(nth) = nth_opt else {
        return emit_repeated_value(&Value::Null, m, env, out);
    };
    if nth <= 0 {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "argument of nth_value must be greater than zero".to_owned(),
        });
    }
    let target_idx = usize::try_from(nth - 1).unwrap_or(usize::MAX);
    let volatile = call.args[0].is_volatile();
    if matches!(frame.end, WindowFrameBound::UnboundedFollowing) {
        let mut target_base: Option<Vec<Value>> = None;
        if target_idx < m {
            let mut i = 0usize;
            while let Some(rec) = reader.next_row()? {
                if i.is_multiple_of(256) {
                    env.rc.check_cancel()?;
                }
                if i == target_idx {
                    target_base = Some(rec[..base_width].to_vec());
                    break;
                }
                i += 1;
            }
        }
        return match target_base {
            Some(ref base) => emit_spilled_target(&call.args[0], base, m, env, out),
            None => emit_repeated_value(&Value::Null, m, env, out),
        };
    }
    if frame.units == WindowFrameUnits::Rows {
        let mut target_base: Option<Vec<Value>> = None;
        let mut nth_val = Value::Null;
        let mut i = 0usize;
        while let Some(rec) = reader.next_row()? {
            if i.is_multiple_of(256) {
                env.rc.check_cancel()?;
            }
            if i == target_idx {
                if volatile {
                    target_base = Some(rec[..base_width].to_vec());
                } else {
                    nth_val = expr::eval_row(&call.args[0], &rec[..base_width], &[], env)?;
                }
            }
            if i >= target_idx {
                if volatile {
                    if let Some(ref base) = target_base {
                        let v = expr::eval_row(&call.args[0], base, &[], env)?;
                        out.append_row(&[v])?;
                    } else {
                        out.append_row(&[Value::Null])?;
                    }
                } else {
                    out.append_row(std::slice::from_ref(&nth_val))?;
                }
            } else {
                out.append_row(&[Value::Null])?;
            }
            i += 1;
        }
        return Ok(());
    }
    let mut state: (Option<Vec<Value>>, Value) = (None, Value::Null);
    for_each_peer_group(
        reader,
        base_width,
        has_order,
        env,
        &mut state,
        |st, i, base| {
            if i == target_idx {
                if volatile {
                    st.0 = Some(base.to_vec());
                } else {
                    st.1 = expr::eval_row(&call.args[0], base, &[], env)?;
                }
            }
            Ok(())
        },
        |st, end_excl, count| {
            if target_idx < end_excl {
                if volatile {
                    if let Some(ref base) = st.0 {
                        emit_spilled_target(&call.args[0], base, count, env, out)
                    } else {
                        emit_repeated_value(&Value::Null, count, env, out)
                    }
                } else {
                    emit_repeated_value(&st.1, count, env, out)
                }
            } else {
                emit_repeated_value(&Value::Null, count, env, out)
            }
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

    if try_eval_spilled_agg_general(
        call, agg_func, input_ty, is_star, frame, part_file, base_width, has_order, env, out,
    )? {
        return Ok(());
    }

    Err(spilled_window_budget_err(m, env))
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
    let freed = state.prepare_finish();
    agg_mem.shrink(freed);
    let res = state.finish(&mut agg_mem)?;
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
            let mut peek_mem = Reservation::new(env.rc);
            let snap = state.peek(&mut peek_mem)?;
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
            let mut peek_mem = Reservation::new(env.rc);
            let snap = st.peek(&mut peek_mem)?;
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
        let (lo, hi) = super::frame::sliding_rows_window(i, m, n_pre, n_fol);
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
        for (k, (_, v)) in ring.iter().enumerate() {
            if k.is_multiple_of(256) {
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
        let freed = state.prepare_finish();
        agg_mem.shrink(freed);
        out.append_row(&[state.finish(&mut agg_mem)?])?;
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
