//! Window frame bound calculation (`ROWS`, `RANGE`, `GROUPS`), peer-group indexing, and
//! PostgreSQL interval parsing for temporal `RANGE` offsets.

use std::cmp::Ordering;

use rizzdb_core::{Error, Result, Value};
use rizzdb_sql::{BoundWindowOrder, TypedExpr, WindowFrame, WindowFrameBound, WindowFrameUnits};

use crate::expr::{self, Env};

/// Returns the SQL standard default frame for a window specification (`RANGE UNBOUNDED PRECEDING
/// TO CURRENT ROW` when `ORDER BY` is present, or the entire partition otherwise).
pub(crate) fn default_frame(has_order: bool) -> WindowFrame {
    if has_order {
        WindowFrame {
            units: WindowFrameUnits::Range,
            start: WindowFrameBound::UnboundedPreceding,
            end: WindowFrameBound::CurrentRow,
        }
    } else {
        WindowFrame {
            units: WindowFrameUnits::Range,
            start: WindowFrameBound::UnboundedPreceding,
            end: WindowFrameBound::UnboundedFollowing,
        }
    }
}

/// Peer-equality on `ORDER BY` / `PARTITION BY` keys (`NULL == NULL`, `-0.0 == 0.0`,
/// `NaN == NaN`, and mixed-scale `Decimal` equal).
pub(crate) fn keys_equal(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            matches!((x, y), (Value::Null, Value::Null)) || x.sql_eq(y).unwrap_or(false)
        })
}

/// Computes peer-group ranges `peer_groups[g] = (start, end_exclusive)` and per-row peer group
/// index `row_peer[i] = g` over a contiguous sorted partition of `m` rows.
pub(crate) fn compute_peer_groups(
    o_keys: &[Vec<Value>],
    has_order: bool,
) -> (Vec<(usize, usize)>, Vec<usize>) {
    let m = o_keys.len();
    if m == 0 {
        return (Vec::new(), Vec::new());
    }
    if !has_order {
        return (vec![(0, m)], vec![0; m]);
    }
    let mut peer_groups = Vec::new();
    let mut row_peer = vec![0; m];
    let mut g_start = 0usize;
    while g_start < m {
        let mut g_end = g_start + 1;
        while g_end < m && keys_equal(&o_keys[g_start], &o_keys[g_end]) {
            g_end += 1;
        }
        let gid = peer_groups.len();
        row_peer[g_start..g_end].fill(gid);
        peer_groups.push((g_start, g_end));
        g_start = g_end;
    }
    (peer_groups, row_peer)
}

/// Precomputed contiguous non-NULL slice `[lo, hi)` of `o_keys[..][0]` within a sorted partition,
/// enabling $O(\log m)$ binary search for `RANGE` offset bounds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NonNullRange {
    lo: usize,
    hi: usize,
}

impl NonNullRange {
    pub(crate) fn from_keys(o_keys: &[Vec<Value>]) -> Self {
        let lo = o_keys
            .iter()
            .position(|k| k.first().is_some_and(|v| *v != Value::Null))
            .unwrap_or(o_keys.len());
        let hi = o_keys
            .iter()
            .rposition(|k| k.first().is_some_and(|v| *v != Value::Null))
            .map_or(lo, |idx| idx + 1);
        Self { lo, hi }
    }
}

/// Computes the inclusive `[start, end]` frame indices within a contiguous partition of length
/// `rows.len()` for row `i`, or `None` if the frame is empty.
#[allow(clippy::too_many_arguments)]
pub(crate) fn frame_bounds(
    frame: &WindowFrame,
    i: usize,
    rows: &[Vec<Value>],
    o_keys: &[Vec<Value>],
    order_by: &[BoundWindowOrder],
    peer_groups: &[(usize, usize)],
    row_peer: &[usize],
    non_null: NonNullRange,
    env: &Env<'_>,
) -> Result<Option<(usize, usize)>> {
    let m = rows.len();
    if m == 0 {
        return Ok(None);
    }
    let cur_row = &rows[i];
    let (fs, fe) = match frame.units {
        WindowFrameUnits::Rows => rows_bounds(frame, i, m, cur_row, env)?,
        WindowFrameUnits::Groups => {
            let Some(pair) = groups_bounds(frame, i, cur_row, peer_groups, row_peer, env)? else {
                return Ok(None);
            };
            pair
        }
        WindowFrameUnits::Range => range_bounds(
            frame,
            i,
            cur_row,
            o_keys,
            order_by,
            peer_groups,
            row_peer,
            non_null,
            env,
        )?,
    };

    Ok(clamp_frame_range(fs, fe, m))
}

fn eval_bound_offset_index(
    bound: &WindowFrameBound,
    base: isize,
    last: isize,
    cur_row: &[Value],
    env: &Env<'_>,
) -> Result<isize> {
    match bound {
        WindowFrameBound::UnboundedPreceding => Ok(0),
        WindowFrameBound::CurrentRow => Ok(base),
        WindowFrameBound::Preceding(e) => {
            Ok(base.saturating_sub(eval_nonneg_int_offset(e, cur_row, env)?))
        }
        WindowFrameBound::Following(e) => {
            Ok(base.saturating_add(eval_nonneg_int_offset(e, cur_row, env)?))
        }
        WindowFrameBound::UnboundedFollowing => Ok(last),
    }
}

fn rows_bounds(
    frame: &WindowFrame,
    i: usize,
    m: usize,
    cur_row: &[Value],
    env: &Env<'_>,
) -> Result<(isize, isize)> {
    let last = (m as isize) - 1;
    let start = eval_bound_offset_index(&frame.start, i as isize, last, cur_row, env)?;
    let end = eval_bound_offset_index(&frame.end, i as isize, last, cur_row, env)?;
    Ok((start, end))
}

fn groups_bounds(
    frame: &WindowFrame,
    i: usize,
    cur_row: &[Value],
    peer_groups: &[(usize, usize)],
    row_peer: &[usize],
    env: &Env<'_>,
) -> Result<Option<(isize, isize)>> {
    let cur_g = row_peer[i] as isize;
    let ng = peer_groups.len() as isize;
    let start_g = eval_bound_offset_index(&frame.start, cur_g, ng - 1, cur_row, env)?;
    let end_g = eval_bound_offset_index(&frame.end, cur_g, ng - 1, cur_row, env)?;
    if start_g >= ng || end_g < 0 || start_g > end_g {
        return Ok(None);
    }
    let s_idx = peer_groups[start_g.max(0) as usize].0 as isize;
    let e_idx = (peer_groups[end_g.min(ng - 1) as usize].1 as isize) - 1;
    Ok(Some((s_idx, e_idx)))
}

#[allow(clippy::too_many_arguments)]
fn range_bounds(
    frame: &WindowFrame,
    i: usize,
    cur_row: &[Value],
    o_keys: &[Vec<Value>],
    order_by: &[BoundWindowOrder],
    peer_groups: &[(usize, usize)],
    row_peer: &[usize],
    non_null: NonNullRange,
    env: &Env<'_>,
) -> Result<(isize, isize)> {
    let m = o_keys.len();
    let (ps, pe) = peer_groups[row_peer[i]];
    let is_desc = order_by.first().is_some_and(|o| o.order.is_desc());
    let tz = env.rc.time_zone();
    let start = match &frame.start {
        WindowFrameBound::UnboundedPreceding => 0,
        WindowFrameBound::CurrentRow => ps as isize,
        WindowFrameBound::UnboundedFollowing => (m as isize) - 1,
        WindowFrameBound::Preceding(e) => {
            let off = eval_range_offset(e, cur_row, env)?;
            range_lower_bound(o_keys, i, ps, &off, true, is_desc, non_null, tz)?
        }
        WindowFrameBound::Following(e) => {
            let off = eval_range_offset(e, cur_row, env)?;
            range_lower_bound(o_keys, i, ps, &off, false, is_desc, non_null, tz)?
        }
    };
    let end = match &frame.end {
        WindowFrameBound::UnboundedPreceding => 0,
        WindowFrameBound::CurrentRow => (pe as isize) - 1,
        WindowFrameBound::UnboundedFollowing => (m as isize) - 1,
        WindowFrameBound::Preceding(e) => {
            let off = eval_range_offset(e, cur_row, env)?;
            range_upper_bound(o_keys, i, pe, &off, true, is_desc, non_null, tz)?
        }
        WindowFrameBound::Following(e) => {
            let off = eval_range_offset(e, cur_row, env)?;
            range_upper_bound(o_keys, i, pe, &off, false, is_desc, non_null, tz)?
        }
    };
    Ok((start, end))
}

pub(crate) fn eval_range_offset(e: &TypedExpr, cur_row: &[Value], env: &Env<'_>) -> Result<Value> {
    let off = expr::eval_row(e, cur_row, &[], env)?;
    validate_nonneg_range_offset(&off)?;
    Ok(off)
}

/// Clamps a SQL integer `ROWS`/`GROUPS` frame offset (`>= 0`) into an `isize` without overflow.
#[inline]
pub(crate) fn clamp_nonneg_int_offset(n: i64) -> Option<isize> {
    if n < 0 {
        None
    } else {
        Some(isize::try_from(n).unwrap_or(isize::MAX / 2))
    }
}

/// Clamps raw `(fs, fe)` frame bounds against a partition of `m` rows into an inclusive
/// `[lo, hi]` range, returning `None` if the frame is empty.
#[inline]
pub(crate) fn clamp_frame_range(fs: isize, fe: isize, m: usize) -> Option<(usize, usize)> {
    if m == 0 {
        return None;
    }
    let last = isize::try_from(m - 1).unwrap_or(isize::MAX);
    let lo = fs.max(0);
    let hi = fe.min(last);
    if lo > hi {
        None
    } else {
        Some((lo as usize, hi as usize))
    }
}

/// Computes the target partition row index for `LAG`/`LEAD` without signed or `usize` wraparound.
#[inline]
pub(crate) fn lag_lead_target_index(i: usize, off: i64, is_lead: bool, m: usize) -> Option<usize> {
    let target = if is_lead {
        (i as i128) + i128::from(off)
    } else {
        (i as i128) - i128::from(off)
    };
    usize::try_from(target).ok().filter(|&idx| idx < m)
}

/// Normalizes a signed `LAG`/`LEAD` offset into `(effective_is_lead, clamped_distance <= m)`
/// without overflowing on `i64::MIN`.
#[inline]
pub(crate) fn normalize_lag_lead_offset(raw: i64, is_lead: bool, m: usize) -> (bool, usize) {
    let eff_lead = if raw < 0 { !is_lead } else { is_lead };
    let dist = usize::try_from(raw.unsigned_abs()).unwrap_or(m).min(m);
    (eff_lead, dist)
}

/// Computes the half-open `[lo, hi)` row slice for a sliding `ROWS BETWEEN n_pre PRECEDING AND
/// n_fol FOLLOWING` frame at row `i < m`, guaranteeing `lo <= i < hi <= m` and
/// `hi - lo <= min(m, n_pre + n_fol + 1)`.
#[inline]
pub(crate) fn sliding_rows_window(
    i: usize,
    m: usize,
    n_pre: usize,
    n_fol: usize,
) -> (usize, usize) {
    let lo = i.saturating_sub(n_pre);
    let hi = i.saturating_add(n_fol).saturating_add(1).min(m);
    (lo, hi)
}

pub(crate) fn eval_nonneg_int_offset(e: &TypedExpr, row: &[Value], env: &Env<'_>) -> Result<isize> {
    let v = expr::eval_row(e, row, &[], env)?;
    if v == Value::Null {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "frame offset must not be null".to_owned(),
        });
    }
    let n = v.as_i64().ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: "ROWS/GROUPS frame offset must be an integer".to_owned(),
    })?;
    clamp_nonneg_int_offset(n).ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: "frame offset must not be negative".to_owned(),
    })
}

/// Evaluates a constant non-negative integer frame bound expression (returns `None` if it
/// references input columns or is volatile).
pub(crate) fn const_nonneg_int_offset(e: &TypedExpr, env: &Env<'_>) -> Result<Option<usize>> {
    if e.is_volatile() || has_column_ref(e) {
        return Ok(None);
    }
    let off = eval_nonneg_int_offset(e, &[], env)?;
    Ok(Some(off.max(0) as usize))
}

/// Evaluates a constant non-negative `RANGE` frame bound expression (returns `None` if it
/// references input columns or is volatile).
pub(crate) fn const_range_offset(e: &TypedExpr, env: &Env<'_>) -> Result<Option<Value>> {
    if e.is_volatile() || has_column_ref(e) {
        return Ok(None);
    }
    eval_range_offset(e, &[], env).map(Some)
}

/// Validates that `off` is type-compatible with a non-NULL `ORDER BY` key `key` for `RANGE`
/// offset bounds (e.g., rejects numeric offsets on temporal `ORDER BY` keys).
pub(crate) fn validate_range_key_offset(key: &Value, off: &Value) -> Result<()> {
    if *key == Value::Null {
        return Ok(());
    }
    let _ = compare_cand_to_bound(key, key, off, true, false, &rizzdb_core::TimeZone::UTC)?;
    Ok(())
}

/// Evaluates a constant signed integer window-argument expression (`LAG`/`LEAD` offset,
/// `NTH_VALUE` index). Returns `Ok(None)` if the expression depends on input columns or is
/// volatile, `Ok(Some(None))` if it evaluates to SQL `NULL`, or `Ok(Some(Some(n)))`.
pub(crate) fn const_signed_int_offset(
    e: &TypedExpr,
    env: &Env<'_>,
    type_err: &str,
) -> Result<Option<Option<i64>>> {
    if e.is_volatile() || has_column_ref(e) {
        return Ok(None);
    }
    let v = expr::eval_row(e, &[], &[], env)?;
    if v == Value::Null {
        return Ok(Some(None));
    }
    let n = v.as_i64().ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: type_err.to_owned(),
    })?;
    Ok(Some(Some(n)))
}

pub(super) fn has_column_ref(e: &TypedExpr) -> bool {
    let mut found = false;
    crate::select::walk(e, |n| {
        if matches!(n, TypedExpr::Column(_)) {
            found = true;
        }
    });
    found
}

fn validate_nonneg_range_offset(v: &Value) -> Result<()> {
    if *v == Value::Null {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "frame offset must not be null".to_owned(),
        });
    }
    if v.is_negative_or_nan_numeric() {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "frame offset must not be negative or NaN".to_owned(),
        });
    }
    match v {
        Value::Interval(iv) => {
            if iv.span_micros() < 0 {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "frame offset must not be negative".to_owned(),
                });
            }
        }
        Value::Text(s) => {
            let iv = rizzdb_core::Interval::parse(s)?;
            if iv.span_micros() < 0 {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "frame offset must not be negative".to_owned(),
                });
            }
        }
        _ => {}
    }
    Ok(())
}

/// First index `j` in `o_keys` satisfying `cand >= bound` in sort order ($O(\log m)$).
#[allow(clippy::too_many_arguments)]
fn range_lower_bound(
    o_keys: &[Vec<Value>],
    i: usize,
    ps: usize,
    off: &Value,
    preceding: bool,
    is_desc: bool,
    non_null: NonNullRange,
    tz: &rizzdb_core::TimeZone,
) -> Result<isize> {
    let cur = &o_keys[i][0];
    if *cur == Value::Null {
        return Ok(ps as isize);
    }
    let slice = &o_keys[non_null.lo..non_null.hi];
    let mut lo = 0usize;
    let mut hi = slice.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let cmp = compare_cand_to_bound(&slice[mid][0], cur, off, preceding, is_desc, tz)?;
        if cmp == Ordering::Less {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    // Preserve trailing NULLs (at `non_null.hi..`) for `UNBOUNDED FOLLOWING` end bounds.
    Ok((non_null.lo + lo) as isize)
}

/// Last index `j` in `o_keys` satisfying `cand <= bound` in sort order ($O(\log m)$).
#[allow(clippy::too_many_arguments)]
fn range_upper_bound(
    o_keys: &[Vec<Value>],
    i: usize,
    pe: usize,
    off: &Value,
    preceding: bool,
    is_desc: bool,
    non_null: NonNullRange,
    tz: &rizzdb_core::TimeZone,
) -> Result<isize> {
    let cur = &o_keys[i][0];
    if *cur == Value::Null {
        return Ok((pe as isize) - 1);
    }
    let slice = &o_keys[non_null.lo..non_null.hi];
    let mut lo = 0usize;
    let mut hi = slice.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let cmp = compare_cand_to_bound(&slice[mid][0], cur, off, preceding, is_desc, tz)?;
        if cmp == Ordering::Greater {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    // Preserve leading NULLs (at `..non_null.lo`) for `UNBOUNDED PRECEDING` start bounds.
    Ok((non_null.lo as isize) + (lo as isize) - 1)
}

fn range_offset_interval(off: &Value) -> Result<rizzdb_core::Interval> {
    match off {
        Value::Interval(iv) => Ok(*iv),
        Value::Text(s) => rizzdb_core::Interval::parse(s),
        _ => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message:
                "RANGE with offset PRECEDING/FOLLOWING for temporal types requires an INTERVAL offset"
                    .to_owned(),
        }),
    }
}

/// Compares `cand` against the target bound `cur ± off` in the sort direction (`ASC` or `DESC`).
pub(crate) fn compare_cand_to_bound(
    cand: &Value,
    cur: &Value,
    off: &Value,
    preceding: bool,
    is_desc: bool,
    tz: &rizzdb_core::TimeZone,
) -> Result<Ordering> {
    let add = preceding == is_desc;
    let raw_cmp = match (cand, cur) {
        _ if cand.is_calendar_temporal() && cur.is_calendar_temporal() => {
            let iv = range_offset_interval(off)?;
            Value::cmp_temporal_range_bound_in_tz(cand, cur, iv, add, tz)?
        }
        (Value::Time(ct), Value::Time(kt)) => {
            let iv = range_offset_interval(off)?;
            let c_us = i128::from(ct.micros());
            let k_us = i128::from(kt.micros());
            let off_us = iv.span_micros();
            let bound = if add {
                k_us.saturating_add(off_us)
            } else {
                k_us.saturating_sub(off_us)
            };
            c_us.cmp(&bound)
        }
        (Value::Interval(ci), Value::Interval(ki)) => {
            let iv = range_offset_interval(off)?;
            let c_us = ci.span_micros();
            let k_us = ki.span_micros();
            let off_us = iv.span_micros();
            let bound = if add {
                k_us.saturating_add(off_us)
            } else {
                k_us.saturating_sub(off_us)
            };
            c_us.cmp(&bound)
        }
        _ if cand.as_i64().is_some() && cur.as_i64().is_some() && off.as_i64().is_some() => {
            let ci = cand.as_i64().expect("checked");
            let ki = cur.as_i64().expect("checked");
            let oi = off.as_i64().expect("checked");
            let bound = if add {
                i128::from(ki) + i128::from(oi)
            } else {
                i128::from(ki) - i128::from(oi)
            };
            i128::from(ci).cmp(&bound)
        }
        _ if !matches!(cand, Value::Float32(_) | Value::Float64(_))
            && !matches!(cur, Value::Float32(_) | Value::Float64(_))
            && !matches!(off, Value::Float32(_) | Value::Float64(_))
            && cand.to_decimal().is_some()
            && cur.to_decimal().is_some()
            && off.to_decimal().is_some() =>
        {
            let cd = cand.to_decimal().expect("checked");
            let kd = cur.to_decimal().expect("checked");
            let od = off.to_decimal().expect("checked");
            let bound = if add {
                kd.checked_add_mixed(od)?
            } else {
                kd.checked_sub_mixed(od)?
            };
            cd.cmp_mixed(bound)
        }
        _ => {
            let cf = numeric_to_f64(cand)?;
            let kf = numeric_to_f64(cur)?;
            let of = numeric_to_f64(off)?;
            let bound = if add { kf + of } else { kf - of };
            cf.total_cmp(&bound)
        }
    };
    Ok(if is_desc { raw_cmp.reverse() } else { raw_cmp })
}

fn numeric_to_f64(v: &Value) -> Result<f64> {
    v.numeric_to_f64().ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: format!("unsupported RANGE offset value: {v:?}"),
    })
}
