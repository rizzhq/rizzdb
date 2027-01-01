//! Exact wide-integer [`AvgAcc`], decimal/i32 numeric operators, and u384 exact comparisons (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::error::{Error, Result};
use crate::value::Value;

use super::decimal::{div_round_half_away, div_u256_decimal, mul_u128_wide};
use super::{DataType, Decimal, MAX_DECIMAL_PRECISION, MIN_DIV_SCALE, NumericOp, POW10};

pub(super) fn eval_i32_op(op: NumericOp, a: i32, b: i32) -> Result<Value> {
    let res = match op {
        NumericOp::Add => a.checked_add(b),
        NumericOp::Sub => a.checked_sub(b),
        NumericOp::Mul => a.checked_mul(b),
        NumericOp::Div => {
            if b == 0 {
                return Err(Error::DivisionByZero);
            }
            a.checked_div(b)
        }
        NumericOp::Rem => {
            if b == 0 {
                return Err(Error::DivisionByZero);
            }
            if a == i32::MIN && b == -1 {
                Some(0)
            } else {
                a.checked_rem(b)
            }
        }
    }
    .ok_or(Error::NumericOverflow)?;
    Ok(Value::Int32(res))
}

pub(super) fn round_int(n: i64, digits: i64) -> Result<i64> {
    if digits >= 0 {
        return Ok(n);
    }
    let shift = digits.unsigned_abs();
    if shift >= 20 {
        return Ok(0);
    }
    let factor = 10_i128.pow(shift as u32);
    let rounded = div_round_half_away(i128::from(n), factor)
        .checked_mul(factor)
        .ok_or(Error::NumericOverflow)?;
    i64::try_from(rounded).map_err(|_| Error::NumericOverflow)
}

/// The scale of `AVG` over `Decimal(p, s)`: `max(s, 16)` places as SQL `/` gives
/// ([`DataType::arith_result`]), fewer when the input's integer digits (which bound the
/// average's) need the room, so an average never overflows (`docs/internals/sql-and-types.md`).
pub(super) fn avg_scale(precision: u8, scale: u8) -> u8 {
    let int_digits = precision.saturating_sub(scale);
    scale
        .max(MIN_DIV_SCALE)
        .min(MAX_DECIMAL_PRECISION.saturating_sub(int_digits))
}

fn signed_u256_to_i192(neg: bool, mag_hi: u128, mag_lo: u128) -> Result<(u128, i64)> {
    if !neg || (mag_hi == 0 && mag_lo == 0) {
        let hi = i64::try_from(mag_hi).map_err(|_| Error::NumericOverflow)?;
        Ok((mag_lo, hi))
    } else {
        let (neg_lo, borrow) = 0u128.overflowing_sub(mag_lo);
        let pos_hi = mag_hi
            .checked_add(u128::from(borrow))
            .ok_or(Error::NumericOverflow)?;
        if pos_hi == (i64::MAX as u128) + 1 && neg_lo == 0 {
            Ok((0, i64::MIN))
        } else if pos_hi <= i64::MAX as u128 {
            Ok((neg_lo, -(pos_hi as i64)))
        } else {
            Err(Error::NumericOverflow)
        }
    }
}

fn add_i192(lo: &mut u128, hi: &mut i64, add_lo: u128, add_hi: i64) -> Result<()> {
    let (new_lo, carry) = lo.overflowing_add(add_lo);
    let new_hi = hi
        .checked_add(add_hi)
        .and_then(|h| h.checked_add(i64::from(carry)))
        .ok_or(Error::NumericOverflow)?;
    *lo = new_lo;
    *hi = new_hi;
    Ok(())
}

fn scale_i192_by_pow10(lo: &mut u128, hi: &mut i64, delta: u8) -> Result<()> {
    if delta == 0 {
        return Ok(());
    }
    let p = POW10[usize::from(delta)] as u128;
    let (neg, abs_hi, abs_lo) = if *hi < 0 {
        let (neg_lo, borrow) = 0u128.overflowing_sub(*lo);
        let neg_hi = (-(i128::from(*hi)) - i128::from(borrow)) as u128;
        (true, neg_hi, neg_lo)
    } else {
        (false, *hi as u128, *lo)
    };
    let (p_hi_0, p_lo) = mul_u128_wide(abs_lo, p);
    let (p_hi_1, p_hi_lo) = mul_u128_wide(abs_hi, p);
    if p_hi_1 != 0 {
        return Err(Error::NumericOverflow);
    }
    let (res_hi, overflow) = p_hi_lo.overflowing_add(p_hi_0);
    if overflow {
        return Err(Error::NumericOverflow);
    }
    let (new_lo, new_hi) = signed_u256_to_i192(neg, res_hi, p_lo)?;
    *lo = new_lo;
    *hi = new_hi;
    Ok(())
}

/// Accumulator for SQL `AVG(...)` over arbitrary expressions (`docs/internals/sql-and-types.md`).
///
/// Produces an exact `Decimal` result (via PostgreSQL's `select_div_scale`) for `Decimal` and
/// mixed integer/`Decimal` inputs, and `Float64` for integer or float inputs.
#[derive(Clone, Debug, Default)]
pub enum AvgAcc {
    /// No non-null values accumulated yet.
    #[default]
    Empty,
    /// Exact integer sum and count (finishes as `Float64`).
    Int {
        /// Exact `i128` running sum.
        sum: i128,
        /// Non-null value count.
        count: u64,
    },
    /// Exact 192-bit signed `Decimal` sum at `scale` and count (finishes as `Decimal`).
    Decimal {
        /// Low 128 bits of the two's-complement 192-bit sum.
        lo: u128,
        /// High 64 signed bits of the two's-complement 192-bit sum.
        hi: i64,
        /// Scale of the accumulated sum.
        scale: u8,
        /// Non-null value count.
        count: u64,
    },
    /// `Float64` sum and count (finishes as `Float64`).
    Float {
        /// Running `f64` sum.
        sum: f64,
        /// Non-null value count.
        count: u64,
    },
    /// Calendar + time [`super::Interval`] sum and count (finishes as `Interval`; `docs/internals/sql-and-types.md`).
    Interval {
        /// Running months total.
        months: i64,
        /// Running days total.
        days: i64,
        /// Running microseconds total.
        micros: i128,
        /// Non-null value count.
        count: u64,
    },
}

impl AvgAcc {
    /// Accumulates a non-null numeric or interval [`Value`] into this `AVG` accumulator.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`] for non-numeric inputs or [`Error::NumericOverflow`] on
    /// accumulator overflow.
    #[allow(clippy::cast_precision_loss)]
    pub fn push(&mut self, val: &Value) -> Result<()> {
        match (&mut *self, val) {
            (Self::Empty, v) if v.as_i64().is_some() => {
                *self = Self::Int {
                    sum: i128::from(v.as_i64().expect("int")),
                    count: 1,
                };
                Ok(())
            }
            (Self::Empty, Value::Decimal(d)) => {
                let u = d.units();
                *self = Self::Decimal {
                    lo: u.cast_unsigned(),
                    hi: if u < 0 { -1 } else { 0 },
                    scale: d.scale(),
                    count: 1,
                };
                Ok(())
            }
            (Self::Empty, v) if v.as_f64().is_some() => {
                *self = Self::Float {
                    sum: v.as_f64().expect("float"),
                    count: 1,
                };
                Ok(())
            }
            (Self::Empty, Value::Interval(iv)) => {
                *self = Self::Interval {
                    months: i64::from(iv.months()),
                    days: i64::from(iv.days()),
                    micros: i128::from(iv.micros()),
                    count: 1,
                };
                Ok(())
            }
            (
                Self::Interval {
                    months,
                    days,
                    micros,
                    count,
                },
                Value::Interval(iv),
            ) => {
                *months = months
                    .checked_add(i64::from(iv.months()))
                    .ok_or(Error::NumericOverflow)?;
                *days = days
                    .checked_add(i64::from(iv.days()))
                    .ok_or(Error::NumericOverflow)?;
                *micros = micros
                    .checked_add(i128::from(iv.micros()))
                    .ok_or(Error::NumericOverflow)?;
                *count += 1;
                Ok(())
            }
            (Self::Int { sum, count }, v) if v.as_i64().is_some() => {
                *sum = sum
                    .checked_add(i128::from(v.as_i64().expect("int")))
                    .ok_or(Error::NumericOverflow)?;
                *count += 1;
                Ok(())
            }
            (Self::Int { sum, count }, Value::Decimal(d)) => {
                let mut lo = sum.cast_unsigned();
                let mut hi = if *sum < 0 { -1 } else { 0 };
                let s = d.scale();
                scale_i192_by_pow10(&mut lo, &mut hi, s)?;
                let u = d.units();
                add_i192(
                    &mut lo,
                    &mut hi,
                    u.cast_unsigned(),
                    if u < 0 { -1 } else { 0 },
                )?;
                *self = Self::Decimal {
                    lo,
                    hi,
                    scale: s,
                    count: *count + 1,
                };
                Ok(())
            }
            (Self::Int { sum, count }, v) if v.as_f64().is_some() => {
                *self = Self::Float {
                    sum: *sum as f64 + v.as_f64().expect("float"),
                    count: *count + 1,
                };
                Ok(())
            }
            (
                Self::Decimal {
                    lo,
                    hi,
                    scale,
                    count,
                },
                Value::Decimal(d),
            ) => {
                let ds = d.scale();
                if ds > *scale {
                    scale_i192_by_pow10(lo, hi, ds - *scale)?;
                    *scale = ds;
                    let u = d.units();
                    add_i192(lo, hi, u.cast_unsigned(), if u < 0 { -1 } else { 0 })?;
                } else if ds < *scale {
                    let u = d.units();
                    let (mag_hi, mag_lo) =
                        mul_u128_wide(u.unsigned_abs(), POW10[usize::from(*scale - ds)] as u128);
                    let (add_lo, add_hi) = signed_u256_to_i192(u < 0, mag_hi, mag_lo)?;
                    add_i192(lo, hi, add_lo, add_hi)?;
                } else {
                    let u = d.units();
                    add_i192(lo, hi, u.cast_unsigned(), if u < 0 { -1 } else { 0 })?;
                }
                *count += 1;
                Ok(())
            }
            (
                Self::Decimal {
                    lo,
                    hi,
                    scale,
                    count,
                },
                v,
            ) if v.as_i64().is_some() => {
                let x = v.as_i64().expect("int");
                let (mag_hi, mag_lo) = mul_u128_wide(
                    i128::from(x).unsigned_abs(),
                    POW10[usize::from(*scale)] as u128,
                );
                let (add_lo, add_hi) = signed_u256_to_i192(x < 0, mag_hi, mag_lo)?;
                add_i192(lo, hi, add_lo, add_hi)?;
                *count += 1;
                Ok(())
            }
            (
                Self::Decimal {
                    lo,
                    hi,
                    scale,
                    count,
                },
                v,
            ) if v.as_f64().is_some() => {
                let dt = DataType::Decimal {
                    precision: MAX_DECIMAL_PRECISION,
                    scale: *scale,
                };
                let cur_sum = dt.avg_finish_i192(*lo, *hi, 1);
                *self = Self::Float {
                    sum: cur_sum + v.as_f64().expect("float"),
                    count: *count + 1,
                };
                Ok(())
            }
            (Self::Float { sum, count }, other) => {
                let Some(f) = other.as_numeric_f64() else {
                    return Err(Error::InvalidQuery {
                        kind: crate::QueryErrorKind::Syntax,
                        message: format!("AVG requires numeric expression, found {other:?}"),
                    });
                };
                *sum += f;
                *count += 1;
                Ok(())
            }
            (_, other) => Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::Syntax,
                message: format!("AVG requires numeric expression, found {other:?}"),
            }),
        }
    }

    /// Combines a Stage-1 partial `(partial_sum, partial_count)` into this `AVG` accumulator,
    /// preserving exact integer (`i128`), `Decimal` (192-bit with scale alignment), and `Float64`
    /// semantics. When `input` is an integer type and `partial_sum` was widened to `Decimal(38, 0)`
    /// to avoid intermediate `i64` overflow, accumulates directly into [`AvgAcc::Int`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`] for non-numeric sums or [`Error::NumericOverflow`] on
    /// accumulator overflow.
    pub fn push_partial(
        &mut self,
        partial_sum: &Value,
        partial_count: u64,
        input: Option<DataType>,
    ) -> Result<()> {
        if partial_count == 0 || matches!(partial_sum, Value::Null) {
            return Ok(());
        }
        if matches!(
            input,
            Some(DataType::Int16 | DataType::Int32 | DataType::Int64)
        ) && let Value::Decimal(d) = partial_sum
            && d.scale() == 0
        {
            let s = d.units();
            match self {
                Self::Empty => {
                    *self = Self::Int {
                        sum: s,
                        count: partial_count,
                    };
                    return Ok(());
                }
                Self::Int { sum, count } => {
                    *sum = sum.checked_add(s).ok_or(Error::NumericOverflow)?;
                    *count = count
                        .checked_add(partial_count)
                        .ok_or(Error::NumericOverflow)?;
                    return Ok(());
                }
                _ => {}
            }
        }
        self.push(partial_sum)?;
        let extra = partial_count - 1;
        if extra > 0 {
            match self {
                Self::Empty => unreachable!("push transitioned Empty"),
                Self::Int { count, .. }
                | Self::Decimal { count, .. }
                | Self::Float { count, .. }
                | Self::Interval { count, .. } => {
                    *count = count.checked_add(extra).ok_or(Error::NumericOverflow)?;
                }
            }
        }
        Ok(())
    }

    /// Finalizes the accumulated `AVG` into a [`Value`] (`Value::Null` if empty), a decimal
    /// average at the scale `AVG` of `input` states ([`DataType::avg_type`]); without the input
    /// type, as for a `Decimal(38, s)` input.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    pub fn finish(self, input: Option<DataType>) -> Result<Value> {
        match self {
            Self::Empty => Ok(Value::Null),
            Self::Int { sum, count } => Ok(Value::float(sum as f64 / count as f64)),
            Self::Decimal {
                lo,
                hi,
                scale,
                count,
            } => {
                let precision = match input {
                    Some(DataType::Decimal { precision, .. }) => precision,
                    _ => MAX_DECIMAL_PRECISION,
                };
                let out = avg_scale(precision, scale);
                Decimal::div_i192_by_u64(lo, hi, scale, count, out).map(Value::Decimal)
            }
            Self::Float { sum, count } => Ok(Value::float(sum / count as f64)),
            Self::Interval {
                months,
                days,
                micros,
                count,
            } => {
                let factor = count as f64;
                let ts_round =
                    |x: f64| crate::f64_math::round_ties_even(x * 1_000_000.0) / 1_000_000.0;
                let m_q = months as f64 / factor;
                let m_res = i32::try_from(crate::f64_math::trunc(m_q) as i64).map_err(|_| {
                    Error::DatetimeFieldOverflow {
                        message: "interval out of range".to_owned(),
                    }
                })?;
                let d_q = days as f64 / factor;
                let mut d_res =
                    i32::try_from(crate::f64_math::trunc(d_q) as i64).map_err(|_| {
                        Error::DatetimeFieldOverflow {
                            message: "interval out of range".to_owned(),
                        }
                    })?;
                let month_rem_days = ts_round((m_q - f64::from(m_res)) * 30.0);
                let month_rem_whole = crate::f64_math::trunc(month_rem_days);
                let mut sec_rem = ts_round(
                    ((d_q - f64::from(d_res)) + (month_rem_days - month_rem_whole)) * 86_400.0,
                );
                let sec_abs = f64::from_bits(sec_rem.to_bits() & !(1u64 << 63));
                if sec_abs >= 86_400.0 {
                    let extra_days = crate::f64_math::trunc(sec_rem / 86_400.0);
                    let extra_i32 = i32::try_from(extra_days as i64).map_err(|_| {
                        Error::DatetimeFieldOverflow {
                            message: "interval out of range".to_owned(),
                        }
                    })?;
                    d_res = d_res.checked_add(extra_i32).ok_or_else(|| {
                        Error::DatetimeFieldOverflow {
                            message: "interval out of range".to_owned(),
                        }
                    })?;
                    sec_rem -= extra_days * 86_400.0;
                }
                let month_rem_i32 = i32::try_from(month_rem_whole as i64).map_err(|_| {
                    Error::DatetimeFieldOverflow {
                        message: "interval out of range".to_owned(),
                    }
                })?;
                d_res = d_res.checked_add(month_rem_i32).ok_or_else(|| {
                    Error::DatetimeFieldOverflow {
                        message: "interval out of range".to_owned(),
                    }
                })?;
                let us_d = crate::f64_math::round_ties_even(
                    micros as f64 / factor + sec_rem * 1_000_000.0,
                );
                let us_res = us_d as i64;
                Ok(Value::Interval(super::Interval::new(m_res, d_res, us_res)))
            }
        }
    }
}

/// A decimal operation, at `scale` fractional digits when the operation's static type states one.
pub(super) fn eval_decimal_op(
    op: NumericOp,
    a: Decimal,
    b: Decimal,
    scale: Option<u8>,
) -> Result<Value> {
    let d = match op {
        NumericOp::Add => a.checked_add_mixed(b),
        NumericOp::Sub => a.checked_sub_mixed(b),
        NumericOp::Mul => a.checked_mul_mixed(b),
        NumericOp::Div => match scale {
            Some(s) => {
                let q = div_u256_decimal(
                    0,
                    a.units().unsigned_abs(),
                    a.scale,
                    b.units().unsigned_abs(),
                    b.scale,
                    (a.units() < 0) ^ (b.units() < 0),
                    Some(s),
                )?;
                // Fewer places only when the integer digits need more room than the type has.
                if q.scale != s {
                    return Err(Error::NumericOverflow);
                }
                Ok(q)
            }
            None => a.checked_div_fixed(b),
        },
        NumericOp::Rem => a.checked_rem_mixed(b),
    }?;
    match scale {
        Some(s) if d.scale != s => d.round_to_scale(s).map(Value::Decimal),
        _ => Ok(Value::Decimal(d)),
    }
}

pub(super) fn canonical_dec_to_f64(d: Decimal) -> f64 {
    d.to_f64()
}

pub(crate) fn cmp_i64_f64(i: i64, f: f64) -> Option<core::cmp::Ordering> {
    if f.is_nan() {
        return Some(core::cmp::Ordering::Less);
    }
    // `-2^63` and `+2^63` are both exact in IEEE-754 f64.
    const MIN_F: f64 = -9_223_372_036_854_775_808.0;
    const MAX_EXCL_F: f64 = 9_223_372_036_854_775_808.0;
    if f < MIN_F {
        return Some(core::cmp::Ordering::Greater);
    }
    if f >= MAX_EXCL_F {
        return Some(core::cmp::Ordering::Less);
    }
    #[allow(clippy::cast_possible_truncation)]
    let trunc = crate::f64_math::trunc(f) as i64;
    let ord = i.cmp(&trunc);
    if ord != core::cmp::Ordering::Equal {
        return Some(ord);
    }
    let frac = crate::f64_math::fract(f);
    if frac == 0.0 {
        Some(core::cmp::Ordering::Equal)
    } else if frac > 0.0 {
        Some(core::cmp::Ordering::Less)
    } else {
        Some(core::cmp::Ordering::Greater)
    }
}

fn u384_from_u128(v: u128) -> [u64; 6] {
    [v as u64, (v >> 64) as u64, 0, 0, 0, 0]
}

fn u384_mul_u64(v: &mut [u64; 6], factor: u64) {
    let mut carry = 0u128;
    let f = u128::from(factor);
    for limb in v.iter_mut() {
        let prod = u128::from(*limb) * f + carry;
        *limb = prod as u64;
        carry = prod >> 64;
    }
    debug_assert_eq!(carry, 0, "u384_mul_u64 overflow");
}

fn u384_mul_pow5(v: &mut [u64; 6], mut exp: u8) {
    // 5^27 = 7_450_580_596_923_828_125 fits in u64; scale <= 38 needs at most two multiplies.
    const POW5_27: u64 = 7_450_580_596_923_828_125;
    while exp >= 27 {
        u384_mul_u64(v, POW5_27);
        exp -= 27;
    }
    if exp > 0 {
        u384_mul_u64(v, 5u64.pow(u32::from(exp)));
    }
}

fn u384_shl(v: &mut [u64; 6], bits: u32) {
    let word_shift = (bits / 64) as usize;
    let bit_shift = bits % 64;
    if word_shift >= 6 {
        *v = [0; 6];
        return;
    }
    if word_shift > 0 {
        for i in (word_shift..6).rev() {
            v[i] = v[i - word_shift];
        }
        for limb in &mut v[..word_shift] {
            *limb = 0;
        }
    }
    if bit_shift > 0 {
        let mut carry = 0u64;
        for limb in v.iter_mut() {
            let next = *limb >> (64 - bit_shift);
            *limb = (*limb << bit_shift) | carry;
            carry = next;
        }
        debug_assert_eq!(carry, 0, "u384_shl overflow");
    }
}

fn u384_cmp(a: &[u64; 6], b: &[u64; 6]) -> core::cmp::Ordering {
    for i in (0..6).rev() {
        let ord = a[i].cmp(&b[i]);
        if ord != core::cmp::Ordering::Equal {
            return ord;
        }
    }
    core::cmp::Ordering::Equal
}

/// Exact mathematical comparison between a 38-digit [`Decimal`] (`u / 10^s`) and an IEEE-754
/// `f64` (`k * 2^p`), with `NaN` ordered greatest (matching [`cmp_i64_f64`] and [`F64::cmp`]).
pub(super) fn cmp_decimal_f64(d: Decimal, f: f64) -> core::cmp::Ordering {
    use core::cmp::Ordering;
    if f.is_nan() {
        return Ordering::Less;
    }
    if f.is_infinite() {
        return if f.is_sign_positive() {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    let (scale, units) = d.canonical_key();
    if f == 0.0 {
        return units.cmp(&0);
    }
    if units == 0 {
        return if f > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    let d_neg = units < 0;
    let f_neg = f < 0.0;
    if d_neg != f_neg {
        return if d_neg {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }
    // Compare positive magnitudes `u / 10^scale` vs `k * 2^p`.
    let bits = f.abs().to_bits();
    let raw_exp = ((bits >> 52) & 0x7FF) as i32;
    let raw_mant = bits & ((1u64 << 52) - 1);
    let (mut k, mut p) = if raw_exp == 0 {
        (raw_mant, -1074i32)
    } else {
        ((1u64 << 52) | raw_mant, raw_exp - 1075)
    };
    let tz = k.trailing_zeros() as i32;
    k >>= tz;
    p += tz;
    // `floor(log2(|f|))`; every non-zero Decimal satisfies `2^-127 < 10^-38 <= |d| < 10^38 < 2^127`.
    let f_msb = (63 - k.leading_zeros() as i32) + p;
    let mag_ord = if f_msb >= 127 {
        Ordering::Less
    } else if f_msb < -127 {
        Ordering::Greater
    } else {
        // Compare `u` vs `k * 5^scale * 2^(p + scale)`: both sides fit in <= 306 bits (< 384).
        let exp2 = p + i32::from(scale);
        let mut lhs = u384_from_u128(units.unsigned_abs());
        let mut rhs = u384_from_u128(u128::from(k));
        u384_mul_pow5(&mut rhs, scale);
        if exp2 >= 0 {
            u384_shl(&mut rhs, exp2.cast_unsigned());
        } else {
            u384_shl(&mut lhs, (-exp2).cast_unsigned());
        }
        u384_cmp(&lhs, &rhs)
    };
    if d_neg { mag_ord.reverse() } else { mag_ord }
}
