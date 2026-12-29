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
    let start = match &frame.start {
        WindowFrameBound::UnboundedPreceding => 0,
        WindowFrameBound::CurrentRow => ps as isize,
        WindowFrameBound::UnboundedFollowing => (m as isize) - 1,
        WindowFrameBound::Preceding(e) => {
            let off = eval_range_offset(e, cur_row, env)?;
            range_lower_bound(o_keys, i, ps, &off, true, is_desc, non_null)?
        }
        WindowFrameBound::Following(e) => {
            let off = eval_range_offset(e, cur_row, env)?;
            range_lower_bound(o_keys, i, ps, &off, false, is_desc, non_null)?
        }
    };
    let end = match &frame.end {
        WindowFrameBound::UnboundedPreceding => 0,
        WindowFrameBound::CurrentRow => (pe as isize) - 1,
        WindowFrameBound::UnboundedFollowing => (m as isize) - 1,
        WindowFrameBound::Preceding(e) => {
            let off = eval_range_offset(e, cur_row, env)?;
            range_upper_bound(o_keys, i, pe, &off, true, is_desc, non_null)?
        }
        WindowFrameBound::Following(e) => {
            let off = eval_range_offset(e, cur_row, env)?;
            range_upper_bound(o_keys, i, pe, &off, false, is_desc, non_null)?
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
    let _ = compare_cand_to_bound(key, key, off, true, false)?;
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
    if let Value::Text(s) = v {
        let us = parse_pg_interval_micros(s)?;
        if us < 0 {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "frame offset must not be negative".to_owned(),
            });
        }
    }
    Ok(())
}

/// First index `j` in `o_keys` satisfying `cand >= bound` in sort order ($O(\log m)$).
fn range_lower_bound(
    o_keys: &[Vec<Value>],
    i: usize,
    ps: usize,
    off: &Value,
    preceding: bool,
    is_desc: bool,
    non_null: NonNullRange,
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
        let cmp = compare_cand_to_bound(&slice[mid][0], cur, off, preceding, is_desc)?;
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
fn range_upper_bound(
    o_keys: &[Vec<Value>],
    i: usize,
    pe: usize,
    off: &Value,
    preceding: bool,
    is_desc: bool,
    non_null: NonNullRange,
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
        let cmp = compare_cand_to_bound(&slice[mid][0], cur, off, preceding, is_desc)?;
        if cmp == Ordering::Greater {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    // Preserve leading NULLs (at `..non_null.lo`) for `UNBOUNDED PRECEDING` start bounds.
    Ok((non_null.lo as isize) + (lo as isize) - 1)
}

/// Compares `cand` against the target bound `cur ± off` in the sort direction (`ASC` or `DESC`).
pub(crate) fn compare_cand_to_bound(
    cand: &Value,
    cur: &Value,
    off: &Value,
    preceding: bool,
    is_desc: bool,
) -> Result<Ordering> {
    let add = preceding == is_desc;
    let raw_cmp = if let (Some(c_us), Some(k_us)) =
        (cand.temporal_micros_i128(), cur.temporal_micros_i128())
    {
        let off_us = match off {
            Value::Text(s) => parse_pg_interval_micros(s)?,
            _ => {
                return Err(Error::InvalidQuery { kind: rizzdb_core::QueryErrorKind::Syntax, message:
                        "RANGE with offset PRECEDING/FOLLOWING for temporal types requires an INTERVAL offset"
                            .to_owned(),
                });
            }
        };
        let bound = if add {
            k_us.saturating_add(off_us)
        } else {
            k_us.saturating_sub(off_us)
        };
        c_us.cmp(&bound)
    } else if let (Some(ci), Some(ki), Some(oi)) = (cand.as_i64(), cur.as_i64(), off.as_i64()) {
        let bound = if add {
            i128::from(ki) + i128::from(oi)
        } else {
            i128::from(ki) - i128::from(oi)
        };
        i128::from(ci).cmp(&bound)
    } else if !matches!(cand, Value::Float32(_) | Value::Float64(_))
        && !matches!(cur, Value::Float32(_) | Value::Float64(_))
        && !matches!(off, Value::Float32(_) | Value::Float64(_))
        && let (Some(cd), Some(kd), Some(od)) =
            (cand.to_decimal(), cur.to_decimal(), off.to_decimal())
    {
        let bound = if add {
            kd.checked_add_mixed(od)?
        } else {
            kd.checked_sub_mixed(od)?
        };
        cd.cmp_mixed(bound)
    } else {
        let cf = numeric_to_f64(cand)?;
        let kf = numeric_to_f64(cur)?;
        let of = numeric_to_f64(off)?;
        let bound = if add { kf + of } else { kf - of };
        cf.total_cmp(&bound)
    };
    Ok(if is_desc { raw_cmp.reverse() } else { raw_cmp })
}

fn numeric_to_f64(v: &Value) -> Result<f64> {
    v.numeric_to_f64().ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: format!("unsupported RANGE offset value: {v:?}"),
    })
}

/// Parses common PostgreSQL interval text formats into microseconds.
fn parse_pg_interval_micros(s: &str) -> Result<i128> {
    const US_PER_SEC: i128 = 1_000_000;
    const US_PER_MIN: i128 = 60 * US_PER_SEC;
    const US_PER_HOUR: i128 = 60 * US_PER_MIN;
    const US_PER_DAY: i128 = 24 * US_PER_HOUR;

    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("invalid interval literal {s:?}"),
        });
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let mut total: i128 = 0;
    let mut i = 0usize;
    while i < parts.len() {
        let tok = parts[i];
        if tok.contains(':') {
            let hms_us = parse_hms_micros(tok, US_PER_HOUR, US_PER_MIN)?;
            total = total
                .checked_add(hms_us)
                .ok_or_else(|| Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!("interval literal out of range: {s:?}"),
                })?;
            i += 1;
            continue;
        }
        let val: f64 = tok.parse().map_err(|_| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("invalid interval literal {s:?}"),
        })?;
        if !val.is_finite() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("invalid interval literal {s:?}"),
            });
        }
        let unit = parts
            .get(i + 1)
            .copied()
            .unwrap_or("days")
            .to_ascii_lowercase();
        let mult = interval_unit_micros(&unit, s, US_PER_SEC, US_PER_MIN, US_PER_HOUR, US_PER_DAY)?;
        let prod = val * mult;
        if !prod.is_finite() || prod.abs() >= (i128::MAX as f64) / 2.0 {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("interval literal out of range: {s:?}"),
            });
        }
        total = total
            .checked_add(prod.round() as i128)
            .ok_or_else(|| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("interval literal out of range: {s:?}"),
            })?;
        i += if parts.get(i + 1).is_some() { 2 } else { 1 };
    }
    Ok(total)
}

fn parse_hms_micros(tok: &str, us_per_hour: i128, us_per_min: i128) -> Result<i128> {
    let (neg, body) = match tok.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, tok.strip_prefix('+').unwrap_or(tok)),
    };
    let hms: Vec<&str> = body.split(':').collect();
    if hms.len() < 2 || hms.len() > 3 {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("invalid interval time component {tok:?}"),
        });
    }
    let h: i128 = hms[0].parse().map_err(|_| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: format!("invalid interval hours in {tok:?}"),
    })?;
    let m: i128 = hms[1].parse().map_err(|_| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: format!("invalid interval minutes in {tok:?}"),
    })?;
    let sec_us: i128 = if hms.len() == 3 {
        let sf: f64 = hms[2].parse().map_err(|_| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("invalid interval seconds in {tok:?}"),
        })?;
        if !sf.is_finite() || sf.abs() >= (i128::MAX as f64) / 4_000_000.0 {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("invalid interval seconds in {tok:?}"),
            });
        }
        (sf * 1_000_000.0).round() as i128
    } else {
        0
    };
    let h_us = h
        .checked_mul(us_per_hour)
        .ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("interval time component out of range: {tok:?}"),
        })?;
    let m_us = m
        .checked_mul(us_per_min)
        .ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("interval time component out of range: {tok:?}"),
        })?;
    let mag = h_us
        .checked_add(m_us)
        .and_then(|v| v.checked_add(sec_us))
        .ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("interval time component out of range: {tok:?}"),
        })?;
    if neg {
        mag.checked_neg().ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("interval time component out of range: {tok:?}"),
        })
    } else {
        Ok(mag)
    }
}

fn interval_unit_micros(
    unit: &str,
    raw: &str,
    us_per_sec: i128,
    us_per_min: i128,
    us_per_hour: i128,
    us_per_day: i128,
) -> Result<f64> {
    match unit {
        "us" | "usec" | "usecs" | "microsecond" | "microseconds" => Ok(1.0),
        "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => Ok(1_000.0),
        "s" | "sec" | "secs" | "second" | "seconds" => Ok(us_per_sec as f64),
        "m" | "min" | "mins" | "minute" | "minutes" => Ok(us_per_min as f64),
        "h" | "hr" | "hrs" | "hour" | "hours" => Ok(us_per_hour as f64),
        "d" | "day" | "days" => Ok(us_per_day as f64),
        "w" | "week" | "weeks" => Ok((7 * us_per_day) as f64),
        _ => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("unsupported interval unit {unit:?} in {raw:?}"),
        }),
    }
}
