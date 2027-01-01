//! Exact base-10 [`Decimal`] arithmetic, scaling, parsing, and formatting (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::fmt;

use crate::error::{Error, Result};

#[cfg(doc)]
use super::DataType;
use super::{Decimal, MAX_DECIMAL_PRECISION, MAX_UNITS, MIN_DIV_SCALE, POW10, invalid_value};

pub(super) const MAX_UNITS_U128: u128 = MAX_UNITS as u128;

/// Divides `num` by positive `den`, rounding half away from zero without intermediate overflow.
#[inline]
pub(super) fn div_round_half_away(num: i128, den: i128) -> i128 {
    debug_assert!(den > 0);
    let q = num / den;
    let abs_r = (num % den).unsigned_abs();
    let u_den = den.unsigned_abs();
    if abs_r >= u_den - abs_r {
        if num >= 0 { q + 1 } else { q - 1 }
    } else {
        q
    }
}

/// Exact widening 128×128 -> 256-bit unsigned product `(hi, lo)`.
#[inline]
pub(super) const fn mul_u128_wide(a: u128, b: u128) -> (u128, u128) {
    let a_lo = a & 0xFFFF_FFFF_FFFF_FFFF;
    let a_hi = a >> 64;
    let b_lo = b & 0xFFFF_FFFF_FFFF_FFFF;
    let b_hi = b >> 64;

    let ll = a_lo * b_lo;
    let lh = a_lo * b_hi;
    let hl = a_hi * b_lo;
    let hh = a_hi * b_hi;

    let (mid1, c1) = (ll >> 64).overflowing_add(lh);
    let (mid2, c2) = mid1.overflowing_add(hl);
    let lo = (ll & 0xFFFF_FFFF_FFFF_FFFF) | (mid2 << 64);
    let hi = hh + (mid2 >> 64) + (((c1 as u128) + (c2 as u128)) << 64);
    (hi, lo)
}

/// Exact 256-by-128 unsigned division `(hi, lo) / den`, returning `(q_hi, q_lo, rem)`.
#[inline]
pub(super) fn div_rem_u256_by_u128(hi: u128, lo: u128, den: u128) -> (u128, u128, u128) {
    debug_assert!(den > 0);
    let q_hi = hi / den;
    let rem_hi = hi % den;
    if rem_hi == 0 {
        return (q_hi, lo / den, lo % den);
    }
    let mut r = rem_hi;
    let mut q_lo = 0u128;
    for shift in (0..128).rev() {
        let bit = (lo >> shift) & 1;
        let carry = r >> 127;
        r = (r << 1) | bit;
        if carry != 0 || r >= den {
            r = r.wrapping_sub(den);
            q_lo |= 1u128 << shift;
        }
    }
    (q_hi, q_lo, r)
}

#[inline]
pub(super) fn u256_add(a: (u128, u128), b: (u128, u128)) -> (u128, u128) {
    let (lo, carry) = a.1.overflowing_add(b.1);
    let hi = a.0 + b.0 + u128::from(carry);
    (hi, lo)
}

#[inline]
fn u256_sub(a: (u128, u128), b: (u128, u128)) -> (u128, u128) {
    debug_assert!(a >= b);
    let (lo, borrow) = a.1.overflowing_sub(b.1);
    let hi = a.0 - b.0 - u128::from(borrow);
    (hi, lo)
}

fn count_decimal_digits(mut n: u128) -> u8 {
    let mut digits = 0u8;
    while n > 0 {
        n /= 10;
        digits += 1;
    }
    digits
}

fn u256_decimal_digits(mut hi: u128, mut lo: u128) -> u32 {
    let mut digits = 0u32;
    while hi != 0 {
        let (q_hi, q_lo, _) = div_rem_u256_by_u128(hi, lo, POW10[38] as u128);
        hi = q_hi;
        lo = q_lo;
        digits += 38;
    }
    digits + u32::from(count_decimal_digits(lo))
}

/// Drops `drop >= 1` decimal digits from `(hi, lo)` with exact single-step half-away-from-zero
/// rounding, returning `Some(q)` when the rounded quotient fits in `u128`.
fn u256_div_pow10_round_half_away(mut hi: u128, mut lo: u128, drop: u32) -> Option<u128> {
    if drop == 0 {
        return (hi == 0).then_some(lo);
    }
    // Truncate by 10^(drop - 1) first, then check the exact leading dropped digit (mod 10):
    // half-away-from-zero depends solely on that digit (>= 5 rounds away from zero).
    let mut rem_trunc = drop - 1;
    while rem_trunc > 0 {
        let step = rem_trunc.min(38);
        let (q_hi, q_lo, _) = div_rem_u256_by_u128(hi, lo, POW10[step as usize] as u128);
        hi = q_hi;
        lo = q_lo;
        rem_trunc -= step;
    }
    let (q_hi, mut q_lo, last_digit) = div_rem_u256_by_u128(hi, lo, 10);
    if q_hi != 0 {
        return None;
    }
    if last_digit >= 5 {
        q_lo = q_lo.checked_add(1)?;
    }
    Some(q_lo)
}

/// Converts a scaled unsigned 256-bit integer `±((hi, lo) × 10^-scale)` into a 38-digit
/// [`Decimal`], performing at most one half-away-from-zero rounding step if `scale > 38` or
/// total digits exceed 38 while fractional digits remain.
fn decimal_from_u256_rounded(hi: u128, lo: u128, neg: bool, scale: u32) -> Result<Decimal> {
    let max_p = u32::from(MAX_DECIMAL_PRECISION);
    if hi == 0 && lo == 0 {
        return Decimal::new(0, u8::try_from(scale.min(max_p)).expect("<= 38"));
    }
    let total_digits = u256_decimal_digits(hi, lo);
    let drop_scale = scale.saturating_sub(max_p);
    let drop_prec = total_digits.saturating_sub(max_p).min(scale);
    let drop = drop_scale.max(drop_prec);
    let mut out_scale = scale - drop;
    let mut q = if drop > 77 {
        0u128
    } else {
        u256_div_pow10_round_half_away(hi, lo, drop).ok_or(Error::NumericOverflow)?
    };
    // Carrying across 38 nines yields exactly 10^38; if fractional digits remain, shifting right
    // by one digit is exact (remainder 0) and avoids spurious overflow.
    if q == POW10[MAX_DECIMAL_PRECISION as usize] as u128 && out_scale > 0 {
        q /= 10;
        out_scale -= 1;
    }
    if q > MAX_UNITS_U128 {
        return Err(Error::NumericOverflow);
    }
    let units_abs = i128::try_from(q).map_err(|_| Error::NumericOverflow)?;
    let units = if neg { -units_abs } else { units_abs };
    let out_scale = u8::try_from(out_scale).map_err(|_| Error::NumericOverflow)?;
    Decimal::new(units, out_scale)
}

/// Computes the normalized PostgreSQL base-10000 `(weight, first_digit)` of unsigned 256-bit
/// `(hi, lo) * 10^-scale` (matching `select_div_scale` in PostgreSQL `numeric.c`).
fn pg_div_weight_and_first_digit(mut hi: u128, mut lo: u128, scale: u8) -> (i32, u16) {
    if hi == 0 && lo == 0 {
        return (0, 0);
    }
    let total_digits = i32::try_from(u256_decimal_digits(hi, lo)).expect("<= 78");
    let msd_pos = (total_digits - 1) - i32::from(scale);
    let weight = msd_pos.div_euclid(4);
    let low_pos = weight * 4;
    let shift = low_pos + i32::from(scale);
    let first_digit = if shift >= 0 {
        let mut rem = shift as u32;
        while rem > 0 {
            let step = rem.min(u32::from(MAX_DECIMAL_PRECISION));
            let (q_hi, q_lo, _) = div_rem_u256_by_u128(hi, lo, POW10[step as usize] as u128);
            hi = q_hi;
            lo = q_lo;
            rem -= step;
        }
        debug_assert_eq!(hi, 0);
        debug_assert!((1..=9999).contains(&lo));
        lo as u16
    } else {
        debug_assert_eq!(hi, 0);
        let scaled = lo * (POW10[(-shift) as usize] as u128);
        debug_assert!((1..=9999).contains(&scaled));
        scaled as u16
    };
    (weight, first_digit)
}

/// PostgreSQL `select_div_scale` (`NUMERIC_MIN_SIG_DIGITS = 16`, base-10000 weight) clamped to
/// RizzDB's 38-digit decimal scale budget (`docs/internals/sql-and-types.md`).
fn pg_select_div_scale(w1: i32, fd1: u16, s1: u8, w2: i32, fd2: u16, s2: u8) -> u8 {
    let mut qweight = w1 - w2;
    if fd1 <= fd2 {
        qweight -= 1;
    }
    let rscale = (16 - qweight * 4)
        .max(i32::from(s1))
        .max(i32::from(s2))
        .max(0);
    u8::try_from(rscale.min(i32::from(MAX_DECIMAL_PRECISION))).expect("0..=38")
}

/// Exact division of `±((a_hi, a_lo) * 10^-a_scale)` by `(b_abs * 10^-b_scale)` using PostgreSQL's
/// `select_div_scale` clamped to `38 - int_digits` with single-step half-away-from-zero rounding.
pub(super) fn div_u256_decimal(
    a_hi: u128,
    a_lo: u128,
    a_scale: u8,
    b_abs: u128,
    b_scale: u8,
    neg: bool,
    fixed_scale: Option<u8>,
) -> Result<Decimal> {
    if b_abs == 0 {
        return Err(Error::DivisionByZero);
    }
    let desired_scale = fixed_scale.unwrap_or_else(|| {
        let (w1, fd1) = pg_div_weight_and_first_digit(a_hi, a_lo, a_scale);
        let (w2, fd2) = pg_div_weight_and_first_digit(0, b_abs, b_scale);
        pg_select_div_scale(w1, fd1, a_scale, w2, fd2, b_scale)
    });
    if a_hi == 0 && a_lo == 0 {
        return Decimal::new(0, desired_scale);
    }

    let int_abs = if b_scale >= a_scale {
        let k = usize::from(b_scale - a_scale);
        let (hi, lo) = if k == 0 {
            (a_hi, a_lo)
        } else if a_hi == 0 {
            mul_u128_wide(a_lo, POW10[k] as u128)
        } else {
            return Err(Error::NumericOverflow);
        };
        let (q_hi, q_lo, _) = div_rem_u256_by_u128(hi, lo, b_abs);
        if q_hi != 0 || q_lo > MAX_UNITS_U128 {
            return Err(Error::NumericOverflow);
        }
        q_lo
    } else {
        let mut h = a_hi;
        let mut l = a_lo;
        let k = usize::from(a_scale - b_scale);
        let (qh, ql, _) = div_rem_u256_by_u128(h, l, POW10[k] as u128);
        h = qh;
        l = ql;
        let (q_hi, q_lo, _) = div_rem_u256_by_u128(h, l, b_abs);
        if q_hi != 0 || q_lo > MAX_UNITS_U128 {
            return Err(Error::NumericOverflow);
        }
        q_lo
    };

    let int_digits = count_decimal_digits(int_abs);
    let max_scale = MAX_DECIMAL_PRECISION.saturating_sub(int_digits);
    let mut target_scale = desired_scale.min(max_scale);
    let exp = i32::from(target_scale) + i32::from(b_scale) - i32::from(a_scale);

    let mut q = if exp < 0 {
        let k = (-exp) as usize;
        let (q_hi, q_lo, _) = div_rem_u256_by_u128(a_hi, a_lo, b_abs);
        if k > usize::from(MAX_DECIMAL_PRECISION) {
            0u128
        } else {
            let p = POW10[k] as u128;
            let (out_hi, mut out_lo, rem_q) = div_rem_u256_by_u128(q_hi, q_lo, p);
            if out_hi != 0 {
                return Err(Error::NumericOverflow);
            }
            // Since `p = 10^k` is even for every `k >= 1`, `2*(rem_q*b + r_b) >= p*b` holds iff
            // `rem_q >= p / 2` regardless of `0 <= r_b < b`.
            if rem_q >= p / 2 {
                out_lo = out_lo.checked_add(1).ok_or(Error::NumericOverflow)?;
            }
            out_lo
        }
    } else {
        let (q_hi, mut q, mut r) = div_rem_u256_by_u128(a_hi, a_lo, b_abs);
        if q_hi != 0 {
            return Err(Error::NumericOverflow);
        }
        let mut rem_exp = exp as u32;
        while rem_exp > 0 {
            let step = rem_exp.min(u32::from(MAX_DECIMAL_PRECISION));
            let p = POW10[step as usize] as u128;
            let (hi, lo) = mul_u128_wide(r, p);
            let (dq_hi, dq, next_r) = div_rem_u256_by_u128(hi, lo, b_abs);
            debug_assert_eq!(dq_hi, 0, "r < d guarantees (r * 10^step) / d < 10^step");
            r = next_r;
            q = q
                .checked_mul(p)
                .and_then(|v| v.checked_add(dq))
                .ok_or(Error::NumericOverflow)?;
            rem_exp -= step;
        }
        if r >= b_abs - r {
            q = q.checked_add(1).ok_or(Error::NumericOverflow)?;
        }
        q
    };

    if q == POW10[MAX_DECIMAL_PRECISION as usize] as u128 && target_scale > 0 {
        q /= 10;
        target_scale -= 1;
    }
    if q > MAX_UNITS_U128 {
        return Err(Error::NumericOverflow);
    }
    let units_abs = i128::try_from(q).map_err(|_| Error::NumericOverflow)?;
    Decimal::new(
        if neg && units_abs != 0 {
            -units_abs
        } else {
            units_abs
        },
        target_scale,
    )
}

impl Decimal {
    #[inline]
    pub(crate) fn from_raw(scale: u8, units: i128) -> Self {
        Self {
            scale,
            units: units.to_ne_bytes(),
        }
    }

    /// The decimal `units × 10^-scale`.
    ///
    /// # Errors
    ///
    /// `InvalidValue` for a scale above 38 or more than 38 digits.
    pub fn new(units: i128, scale: u8) -> Result<Decimal> {
        if scale > MAX_DECIMAL_PRECISION {
            return Err(invalid_value(format!(
                "decimal scale {scale} above {MAX_DECIMAL_PRECISION}"
            )));
        }
        if units.unsigned_abs() > MAX_UNITS_U128 {
            return Err(invalid_value(format!(
                "decimal units {units} above {MAX_DECIMAL_PRECISION} digits"
            )));
        }
        Ok(Self::from_raw(scale, units))
    }

    /// The integer `units` of `units × 10^-scale`.
    #[inline]
    pub fn units(self) -> i128 {
        i128::from_ne_bytes(self.units)
    }

    /// The scale.
    #[inline]
    pub fn scale(self) -> u8 {
        self.scale
    }

    /// Correctly-rounded conversion to `f64`, canonicalized by stripping trailing fractional zeros
    /// so equal decimals of different scales convert identically and any decimal mathematically
    /// equal to an IEEE-754 `f64` converts to that exact `f64` without double-rounding.
    #[allow(clippy::cast_precision_loss)]
    pub fn to_f64(self) -> f64 {
        let (scale, u) = self.canonical_key();
        if scale == 0 {
            return u as f64;
        }
        if scale <= 22 && u.unsigned_abs() <= (1u128 << 53) {
            return u as f64 / POW10[usize::from(scale)] as f64;
        }
        self.to_string()
            .parse::<f64>()
            .unwrap_or_else(|_| u as f64 / crate::f64_math::pow10_i32(i32::from(scale)))
    }

    /// Normalizes a scientific-notation decimal string (`[-+][digits][.digits][eE][+-]?digits`)
    /// into plain fixed-point text with bounded allocation. Returns `Ok(None)` when `text` has no
    /// exponent, `Ok(Some(plain))` on valid scientific notation, `Err(Error::NumericOverflow)`
    /// when the integer part exceeds 38 digits, or `Err(Error::InvalidValue)` on syntax error.
    fn normalize_sci_decimal(
        text: &str,
        allow_underflow_zero: bool,
        max_frac_keep: usize,
    ) -> Result<Option<String>> {
        let trimmed = text.trim();
        let Some(e_pos) = trimmed.find(['e', 'E']) else {
            return Ok(None);
        };
        let bad = || invalid_value(format!("{text:?} is not a valid Decimal literal"));
        let mantissa = &trimmed[..e_pos];
        let exp_str = &trimmed[e_pos + 1..];
        if exp_str.is_empty() || exp_str.contains(['e', 'E']) {
            return Err(bad());
        }
        let (exp_neg, exp_digits) = match exp_str.as_bytes().first() {
            Some(b'-') => (true, &exp_str[1..]),
            Some(b'+') => (false, &exp_str[1..]),
            _ => (false, exp_str),
        };
        if exp_digits.is_empty() || !exp_digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        let exp_abs: i64 = exp_digits.parse().unwrap_or(i64::MAX / 2);
        let exp: i64 = if exp_neg { -exp_abs } else { exp_abs };

        let (negative, rest) = match mantissa.as_bytes().first() {
            Some(b'-') => (true, &mantissa[1..]),
            Some(b'+') => (false, &mantissa[1..]),
            _ => (false, mantissa),
        };
        let (int_raw, frac_raw) = rest.split_once('.').unwrap_or((rest, ""));
        let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if (int_raw.is_empty() && frac_raw.is_empty())
            || !all_digits(int_raw)
            || !all_digits(frac_raw)
            || rest.contains('.') && frac_raw.contains('.')
        {
            return Err(bad());
        }
        let all: String = int_raw.chars().chain(frac_raw.chars()).collect();
        let Some(first_nz) = all.bytes().position(|b| b != b'0') else {
            return Ok(Some("0".to_owned()));
        };
        let last_nz = all.bytes().rposition(|b| b != b'0').unwrap_or(first_nz);
        let sig = &all[first_nz..=last_nz];
        // Position of decimal point relative to `sig[0]`.
        let dec_pos = (int_raw.len() as i64)
            .saturating_sub(first_nz as i64)
            .saturating_add(exp);
        if dec_pos > i64::from(MAX_DECIMAL_PRECISION) {
            return Err(Error::NumericOverflow);
        }
        let mut out = String::with_capacity(64);
        if negative {
            out.push('-');
        }
        if dec_pos <= 0 {
            let lead_zeros_u64 = dec_pos.unsigned_abs();
            if lead_zeros_u64 > max_frac_keep as u64 {
                if allow_underflow_zero {
                    return Ok(Some("0".to_owned()));
                }
                return Err(bad());
            }
            let lead_zeros = lead_zeros_u64 as usize;
            out.push_str("0.");
            for _ in 0..lead_zeros {
                out.push('0');
            }
            let keep = (max_frac_keep + 2)
                .saturating_sub(lead_zeros)
                .min(sig.len());
            if !allow_underflow_zero && lead_zeros + sig.len() > max_frac_keep {
                return Err(bad());
            }
            out.push_str(&sig[..keep]);
        } else {
            let dp = dec_pos as usize;
            if dp >= sig.len() {
                out.push_str(sig);
                for _ in 0..(dp - sig.len()) {
                    out.push('0');
                }
            } else {
                out.push_str(&sig[..dp]);
                out.push('.');
                let frac_part = &sig[dp..];
                if !allow_underflow_zero && frac_part.len() > max_frac_keep {
                    return Err(bad());
                }
                let keep = frac_part.len().min(max_frac_keep + 2);
                out.push_str(&frac_part[..keep]);
            }
        }
        Ok(Some(out))
    }

    /// Parses `[-+][digits][.digits][eE[+-]?digits]` at `scale` (at least one digit, and digits
    /// after a point): at most `scale` fraction digits (padded with zeros, never rounded) and at
    /// most 38 digits in all.
    ///
    /// # Errors
    ///
    /// `InvalidValue` for any other text, too many fraction digits or too many digits.
    pub fn parse(text: &str, scale: u8) -> Result<Decimal> {
        let bad = || invalid_value(format!("{text:?} is not a decimal at scale {scale}"));
        if scale > MAX_DECIMAL_PRECISION {
            return Err(bad());
        }
        if let Some(plain) =
            Self::normalize_sci_decimal(text, false, usize::from(scale)).map_err(|_| bad())?
        {
            return Self::parse(&plain, scale);
        }
        let (negative, rest) = match text.as_bytes().first() {
            Some(b'-') => (true, &text[1..]),
            Some(b'+') => (false, &text[1..]),
            _ => (false, text),
        };
        let (int, frac) = rest.split_once('.').unwrap_or((rest, ""));
        let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if int.is_empty() && frac.is_empty()
            || !digits(int)
            || !digits(frac)
            || rest.contains('.') && frac.is_empty()
            || frac.len() > usize::from(scale)
        {
            return Err(bad());
        }
        let mut units: i128 = 0;
        let padded = frac
            .bytes()
            .chain(core::iter::repeat(b'0'))
            .take(usize::from(scale));
        for b in int.bytes().chain(padded) {
            units = units
                .checked_mul(10)
                .and_then(|u| u.checked_add(i128::from(b - b'0')))
                .filter(|u| *u <= MAX_UNITS)
                .ok_or_else(bad)?;
        }
        Decimal::new(if negative { -units } else { units }, scale)
    }

    /// Parses `[-+][digits][.digits][eE[+-]?digits]` for SQL assignment/cast into
    /// `NUMERIC(precision, scale)`, rounding excess fractional digits half away from zero
    /// (`docs/internals/sql-and-types.md`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidValue`] (`22P02`) on invalid syntax and [`Error::NumericOverflow`]
    /// (`22003`) when the rounded magnitude exceeds `precision` decimal digits.
    pub fn parse_rounded(text: &str, precision: u8, scale: u8) -> Result<Decimal> {
        let bad = || invalid_value(format!("{text:?} is not a decimal at scale {scale}"));
        if precision == 0 || precision > MAX_DECIMAL_PRECISION || scale > precision {
            return Err(Error::NumericOverflow);
        }
        if let Some(plain) = Self::normalize_sci_decimal(text, true, usize::from(scale))? {
            return Self::parse_rounded(&plain, precision, scale);
        }
        let trimmed = text.trim();
        let (negative, rest) = match trimmed.as_bytes().first() {
            Some(b'-') => (true, &trimmed[1..]),
            Some(b'+') => (false, &trimmed[1..]),
            _ => (false, trimmed),
        };
        let (int_raw, frac_raw) = rest.split_once('.').unwrap_or((rest, ""));
        let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if (int_raw.is_empty() && frac_raw.is_empty())
            || !all_digits(int_raw)
            || !all_digits(frac_raw)
            || (rest.contains('.') && int_raw.is_empty() && frac_raw.is_empty())
        {
            return Err(bad());
        }
        let int_trimmed = int_raw.trim_start_matches('0');
        let max_int_digits = usize::from(precision - scale);
        if int_trimmed.len() > max_int_digits {
            return Err(Error::NumericOverflow);
        }
        let target_scale = usize::from(scale);
        let round_up = frac_raw
            .as_bytes()
            .get(target_scale)
            .is_some_and(|&b| b >= b'5');

        let mut units: u128 = 0;
        let kept_frac = frac_raw
            .bytes()
            .take(target_scale)
            .chain(core::iter::repeat(b'0'))
            .take(target_scale);
        for b in int_trimmed.bytes().chain(kept_frac) {
            units = units
                .checked_mul(10)
                .and_then(|u| u.checked_add(u128::from(b - b'0')))
                .ok_or(Error::NumericOverflow)?;
        }
        if round_up {
            units = units.checked_add(1).ok_or(Error::NumericOverflow)?;
        }
        let max_allowed = (POW10[usize::from(precision)] - 1) as u128;
        if units > max_allowed {
            return Err(Error::NumericOverflow);
        }
        let signed = i128::try_from(units).map_err(|_| Error::NumericOverflow)?;
        Decimal::new(
            if negative && signed != 0 {
                -signed
            } else {
                signed
            },
            scale,
        )
        .map_err(|_| Error::NumericOverflow)
    }

    /// Parses an untyped SQL fixed-point decimal literal `[-+][digits][.digits][eE[+-]?digits]` at
    /// its exact natural scale (up to 38 digits), trimming leading integer zeros and trimming
    /// excess trailing fractional zeros only when required to fit the 38-digit bound without
    /// precision loss (`docs/internals/sql-and-types.md`).
    ///
    /// # Errors
    ///
    /// `InvalidValue` for malformed text or literals exceeding 38 significant decimal digits.
    pub fn parse_untyped(text: &str) -> Result<Decimal> {
        Self::parse_untyped_signed(text, false)
    }

    /// Parses an untyped SQL fixed-point decimal literal, optionally negating the sign without
    /// allocating a temporary string (`docs/internals/sql-and-types.md`).
    pub fn parse_untyped_signed(text: &str, negate: bool) -> Result<Decimal> {
        let bad = || invalid_value(format!("{text:?} is not a valid Decimal literal"));
        if let Some(plain) =
            Self::normalize_sci_decimal(text, false, usize::from(MAX_DECIMAL_PRECISION))
                .map_err(|_| bad())?
        {
            return Self::parse_untyped_signed(&plain, negate);
        }
        let (sign_neg, rest) = match text.as_bytes().first() {
            Some(b'-') => (true, &text[1..]),
            Some(b'+') => (false, &text[1..]),
            _ => (false, text),
        };
        let negative = sign_neg ^ negate;
        let (int_raw, frac_raw) = rest.split_once('.').unwrap_or((rest, ""));
        let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if (int_raw.is_empty() && frac_raw.is_empty())
            || !all_digits(int_raw)
            || !all_digits(frac_raw)
            || (rest.contains('.') && frac_raw.is_empty())
        {
            return Err(bad());
        }
        let int_trimmed = int_raw.trim_start_matches('0');
        let mut frac = frac_raw;
        // Trim excess trailing fractional zeros only when the raw precision/scale exceeds 38,
        // preserving the declared scale for ordinary literals like `0.20` or `1.50`.
        let max_p = usize::from(MAX_DECIMAL_PRECISION);
        if frac.len() > max_p || int_trimmed.len() + frac.len() > max_p {
            let needed = int_trimmed
                .len()
                .saturating_add(frac.len())
                .saturating_sub(max_p)
                .max(frac.len().saturating_sub(max_p));
            let trailing_zeros = frac.bytes().rev().take_while(|&b| b == b'0').count();
            if trailing_zeros < needed {
                return Err(bad());
            }
            frac = &frac[..frac.len() - needed];
        }
        let scale = u8::try_from(frac.len()).map_err(|_| bad())?;
        let mut units: i128 = 0;
        for b in int_trimmed.bytes().chain(frac.bytes()) {
            units = units
                .checked_mul(10)
                .and_then(|u| u.checked_add(i128::from(b - b'0')))
                .filter(|u| *u <= MAX_UNITS)
                .ok_or_else(bad)?;
        }
        Decimal::new(if negative { -units } else { units }, scale)
    }

    /// The sum of two decimals of one scale; `None` for different scales or more than 38 digits
    /// (used only by `SUM`, docs/internals/sql-and-types.md).
    pub fn checked_add(self, o: Decimal) -> Option<Decimal> {
        if self.scale != o.scale {
            return None;
        }
        Decimal::new(self.units().checked_add(o.units())?, self.scale).ok()
    }

    fn add_sub_mixed(self, other: Decimal, sub: bool) -> Result<Decimal> {
        let s = self.scale.max(other.scale);
        let a_u = self.units();
        let b_u = other.units();
        let a_neg = a_u < 0;
        let b_neg = (b_u < 0) ^ sub;
        let a_mag = mul_u128_wide(
            a_u.unsigned_abs(),
            POW10[usize::from(s - self.scale)] as u128,
        );
        let b_mag = mul_u128_wide(
            b_u.unsigned_abs(),
            POW10[usize::from(s - other.scale)] as u128,
        );
        let (res_neg, res_mag) = if a_neg == b_neg {
            (a_neg, u256_add(a_mag, b_mag))
        } else if a_mag >= b_mag {
            (a_neg, u256_sub(a_mag, b_mag))
        } else {
            (b_neg, u256_sub(b_mag, a_mag))
        };
        if res_mag.0 != 0 || res_mag.1 > MAX_UNITS_U128 {
            return Err(Error::NumericOverflow);
        }
        let mag = i128::try_from(res_mag.1).map_err(|_| Error::NumericOverflow)?;
        Decimal::new(if res_neg { -mag } else { mag }, s)
    }

    /// Exact sum of two decimals of arbitrary scales (`0..=38`) at `max(s1, s2)` via exact
    /// intermediate math (`docs/internals/sql-and-types.md`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::NumericOverflow`] if the aligned sum exceeds 38 decimal digits.
    pub fn checked_add_mixed(self, other: Decimal) -> Result<Decimal> {
        self.add_sub_mixed(other, false)
    }

    /// Exact difference of two decimals of arbitrary scales (`0..=38`) at `max(s1, s2)`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NumericOverflow`] if the aligned difference exceeds 38 decimal digits.
    pub fn checked_sub_mixed(self, other: Decimal) -> Result<Decimal> {
        self.add_sub_mixed(other, true)
    }

    /// Product of two decimals of arbitrary scales (`0..=38`) using exact 256-bit multiplication,
    /// rounding half away from zero if `s1 + s2 > 38` or `|product| >= 10^38`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NumericOverflow`] if the integer part exceeds 38 decimal digits.
    pub fn checked_mul_mixed(self, other: Decimal) -> Result<Decimal> {
        let a_u = self.units();
        let b_u = other.units();
        let neg = (a_u < 0) ^ (b_u < 0);
        let (hi, lo) = mul_u128_wide(a_u.unsigned_abs(), b_u.unsigned_abs());
        let scale = u32::from(self.scale) + u32::from(other.scale);
        decimal_from_u256_rounded(hi, lo, neg, scale)
    }

    /// Quotient of two decimals using PostgreSQL's `select_div_scale` rule
    /// (`NUMERIC_MIN_SIG_DIGITS = 16`, base-10000 weight) clamped to `38 - int_digits` with
    /// single-step half-away-from-zero rounding (`docs/internals/sql-and-types.md`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::DivisionByZero`] on division by zero, or [`Error::NumericOverflow`] if the
    /// integer part exceeds 38 decimal digits.
    pub fn checked_div_mixed(self, other: Decimal) -> Result<Decimal> {
        let a_u = self.units();
        let b_u = other.units();
        let neg = (a_u < 0) ^ (b_u < 0);
        div_u256_decimal(
            0,
            a_u.unsigned_abs(),
            self.scale,
            b_u.unsigned_abs(),
            other.scale,
            neg,
            None,
        )
    }

    /// SQL `/` on decimals: the quotient at `max(s1, s2, MIN_DIV_SCALE)` fractional digits
    /// (half away from zero), fewer only when its integer digits need the room, so every quotient
    /// of one expression has the scale [`DataType::arith_result`] states for it (docs/internals/sql-and-types.md).
    ///
    /// # Errors
    ///
    /// As [`Decimal::checked_div_mixed`].
    pub fn checked_div_fixed(self, other: Decimal) -> Result<Decimal> {
        let a_u = self.units();
        let b_u = other.units();
        div_u256_decimal(
            0,
            a_u.unsigned_abs(),
            self.scale,
            b_u.unsigned_abs(),
            other.scale,
            (a_u < 0) ^ (b_u < 0),
            Some(self.scale.max(other.scale).max(MIN_DIV_SCALE)),
        )
    }

    /// The quotient of a signed 192-bit sum (`(hi * 2^128 + lo) * 10^-scale`) divided by
    /// `count > 0`, at `out_scale` fractional digits (half away from zero; `docs/internals/sql-and-types.md`).
    pub(super) fn div_i192_by_u64(
        lo: u128,
        hi: i64,
        scale: u8,
        count: u64,
        out_scale: u8,
    ) -> Result<Decimal> {
        debug_assert!(count > 0);
        let (neg, abs_hi, abs_lo) = if hi < 0 {
            let (neg_lo, borrow) = 0u128.overflowing_sub(lo);
            let neg_hi = (-(i128::from(hi)) - i128::from(borrow)) as u128;
            (true, neg_hi, neg_lo)
        } else {
            (false, hi as u128, lo)
        };
        let q = div_u256_decimal(
            abs_hi,
            abs_lo,
            scale,
            u128::from(count),
            0,
            neg,
            Some(out_scale),
        )?;
        // The quotient keeps fewer places only when its integer digits need the room.
        if q.scale() == out_scale {
            Ok(q)
        } else {
            Err(Error::NumericOverflow)
        }
    }

    /// Exact remainder of two decimals of arbitrary scales (`0..=38`) at `max(s1, s2)`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::DivisionByZero`] on division by zero.
    pub fn checked_rem_mixed(self, other: Decimal) -> Result<Decimal> {
        let a_u = self.units();
        let b_u = other.units();
        if b_u == 0 {
            return Err(Error::DivisionByZero);
        }
        let s = self.scale.max(other.scale);
        let neg = a_u < 0;
        let rem_abs = if self.scale == other.scale {
            a_u.unsigned_abs() % b_u.unsigned_abs()
        } else if self.scale < other.scale {
            let k = usize::from(other.scale - self.scale);
            let (hi, lo) = mul_u128_wide(a_u.unsigned_abs(), POW10[k] as u128);
            let (_, _, r) = div_rem_u256_by_u128(hi, lo, b_u.unsigned_abs());
            r
        } else {
            let k = usize::from(self.scale - other.scale);
            let (den_hi, den_lo) = mul_u128_wide(b_u.unsigned_abs(), POW10[k] as u128);
            if den_hi != 0 {
                a_u.unsigned_abs()
            } else {
                a_u.unsigned_abs() % den_lo
            }
        };
        let mag = i128::try_from(rem_abs).map_err(|_| Error::NumericOverflow)?;
        Decimal::new(if neg { -mag } else { mag }, s)
    }

    /// Rounds this decimal half away from zero to `digits` places right of the decimal point
    /// (negative `digits` rounds to powers of 10 with scale 0).
    ///
    /// # Errors
    ///
    /// Returns [`Error::NumericOverflow`] if rounding away from zero overflows 38 digits.
    pub fn round(self, digits: i64) -> Result<Decimal> {
        let s = i64::from(self.scale);
        if digits >= s {
            return Ok(self);
        }
        let drop = s.saturating_sub(digits);
        if drop > i64::from(MAX_DECIMAL_PRECISION) {
            let out_scale = if digits >= 0 {
                u8::try_from(digits).unwrap_or(0).min(MAX_DECIMAL_PRECISION)
            } else {
                0
            };
            return Decimal::new(0, out_scale);
        }
        let factor = POW10[drop as usize];
        let rounded = div_round_half_away(self.units(), factor);
        if digits >= 0 {
            let out_scale = u8::try_from(digits).map_err(|_| Error::NumericOverflow)?;
            Decimal::new(rounded, out_scale).map_err(|_| Error::NumericOverflow)
        } else {
            let shift = (-digits) as usize;
            if shift > usize::from(MAX_DECIMAL_PRECISION) {
                return if rounded == 0 {
                    Decimal::new(0, 0)
                } else {
                    Err(Error::NumericOverflow)
                };
            }
            let scaled = rounded
                .checked_mul(POW10[shift])
                .ok_or(Error::NumericOverflow)?;
            if scaled.unsigned_abs() > MAX_UNITS_U128 {
                return Err(Error::NumericOverflow);
            }
            Decimal::new(scaled, 0).map_err(|_| Error::NumericOverflow)
        }
    }

    /// Largest integer `Decimal` (scale 0) less than or equal to `self`.
    pub fn floor(self) -> Result<Decimal> {
        if self.scale == 0 {
            return Ok(self);
        }
        let factor = POW10[usize::from(self.scale)];
        Decimal::new(self.units().div_euclid(factor), 0)
    }

    /// Smallest integer `Decimal` (scale 0) greater than or equal to `self`.
    pub fn ceil(self) -> Result<Decimal> {
        if self.scale == 0 {
            return Ok(self);
        }
        let factor = POW10[usize::from(self.scale)];
        Decimal::new(-((-self.units()).div_euclid(factor)), 0)
    }

    /// Encodes `self` into PostgreSQL v3 binary `NUMERIC` wire format (`ndigits`, `weight`,
    /// `sign`, `dscale`, base-10000 big-endian `i16` digits).
    pub fn write_pg_binary(&self, out: &mut Vec<u8>) {
        const NUMERIC_POS: u16 = 0x0000;
        const NUMERIC_NEG: u16 = 0x4000;

        let u = self.units();
        let dscale = u16::from(self.scale);
        if u == 0 {
            out.extend_from_slice(&0_i16.to_be_bytes());
            out.extend_from_slice(&0_i16.to_be_bytes());
            out.extend_from_slice(&NUMERIC_POS.to_be_bytes());
            out.extend_from_slice(&dscale.to_be_bytes());
            return;
        }

        let sign = if u < 0 { NUMERIC_NEG } else { NUMERIC_POS };
        let abs = u.unsigned_abs();
        let s = usize::from(self.scale);
        let p = POW10[s] as u128;
        let mut int_part = abs / p;
        let mut frac_part = abs % p;

        let mut int_groups = Vec::with_capacity(10);
        while int_part > 0 {
            int_groups.push((int_part % 10_000) as i16);
            int_part /= 10_000;
        }
        int_groups.reverse();

        let mut frac_groups = Vec::with_capacity(s.div_ceil(4));
        let rem_digits = s % 4;
        if rem_digits != 0 {
            let low_mod = POW10[rem_digits] as u128;
            let last_group = ((frac_part % low_mod) * (POW10[4 - rem_digits] as u128)) as i16;
            frac_part /= low_mod;
            frac_groups.push(last_group);
        }
        for _ in 0..(s / 4) {
            frac_groups.push((frac_part % 10_000) as i16);
            frac_part /= 10_000;
        }
        frac_groups.reverse();

        let mut weight = i16::try_from(int_groups.len()).expect("<= 10 groups") - 1;
        let mut all = int_groups;
        all.extend(frac_groups);

        let mut start = 0usize;
        while start < all.len() && all[start] == 0 {
            start += 1;
            weight -= 1;
        }
        let mut end = all.len();
        while end > start && all[end - 1] == 0 {
            end -= 1;
        }
        let digits = &all[start..end];
        let ndigits = i16::try_from(digits.len()).expect("<= 20 groups");

        out.reserve(8 + digits.len() * 2);
        out.extend_from_slice(&ndigits.to_be_bytes());
        out.extend_from_slice(&weight.to_be_bytes());
        out.extend_from_slice(&sign.to_be_bytes());
        out.extend_from_slice(&dscale.to_be_bytes());
        for &d in digits {
            out.extend_from_slice(&d.to_be_bytes());
        }
    }

    /// Decodes a PostgreSQL v3 binary `NUMERIC` wire cell (`ndigits`, `weight`, `sign`,
    /// `dscale`, base-10000 `i16` digits).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidValue`] for malformed/non-finite cells (`NaN`, `±Infinity`,
    /// truncated payload, out-of-range digits) or [`Error::NumericOverflow`] if the value exceeds
    /// 38 decimal digits.
    pub fn decode_pg_binary(bytes: &[u8]) -> Result<Decimal> {
        use core::fmt::Write as _;

        const NUMERIC_POS: u16 = 0x0000;
        const NUMERIC_NEG: u16 = 0x4000;
        const NUMERIC_NAN: u16 = 0xC000;
        const NUMERIC_PINF: u16 = 0xD000;
        const NUMERIC_NINF: u16 = 0xF000;

        if bytes.len() < 8 {
            return Err(invalid_value("binary NUMERIC expects at least 8 bytes"));
        }
        let ndigits = i16::from_be_bytes([bytes[0], bytes[1]]);
        let weight = i16::from_be_bytes([bytes[2], bytes[3]]);
        let sign = u16::from_be_bytes([bytes[4], bytes[5]]);
        let dscale = u16::from_be_bytes([bytes[6], bytes[7]]);
        if ndigits < 0 {
            return Err(invalid_value("binary NUMERIC negative ndigits"));
        }
        let nd = usize::try_from(ndigits).expect("non-negative");
        let expected_len = 8usize
            .checked_add(nd.checked_mul(2).ok_or(Error::NumericOverflow)?)
            .ok_or(Error::NumericOverflow)?;
        if bytes.len() != expected_len {
            return Err(invalid_value(format!(
                "binary NUMERIC length mismatch: expected {expected_len}, got {}",
                bytes.len()
            )));
        }
        let negative = match sign {
            NUMERIC_POS => false,
            NUMERIC_NEG => true,
            NUMERIC_NAN => return Err(invalid_value("NUMERIC NaN is not supported")),
            NUMERIC_PINF | NUMERIC_NINF => {
                return Err(invalid_value("NUMERIC Infinity is not supported"));
            }
            other => {
                return Err(invalid_value(format!(
                    "invalid binary NUMERIC sign: 0x{other:04x}"
                )));
            }
        };
        if dscale > u16::from(MAX_DECIMAL_PRECISION) {
            return Err(Error::NumericOverflow);
        }
        let scale = dscale as u8;

        let mut digits = Vec::with_capacity(nd);
        for &chunk in bytes[8..].as_chunks::<2>().0 {
            let d = i16::from_be_bytes(chunk);
            if !(0..10_000).contains(&d) {
                return Err(invalid_value(format!(
                    "binary NUMERIC digit out of range: {d}"
                )));
            }
            digits.push(d);
        }

        let mut start = 0usize;
        let mut eff_weight = i32::from(weight);
        while start < digits.len() && digits[start] == 0 {
            start += 1;
            eff_weight = eff_weight.checked_sub(1).ok_or(Error::NumericOverflow)?;
        }
        let digits = &digits[start..];
        if digits.is_empty() {
            return Decimal::new(0, scale);
        }
        if !(-10..=9).contains(&eff_weight) {
            return Err(Error::NumericOverflow);
        }

        let frac_groups = usize::from(scale).div_ceil(4);
        let last_used_g = eff_weight + i32::try_from(frac_groups).expect("<= 10");
        let after_idx = if last_used_g < -1 {
            0
        } else {
            usize::try_from(last_used_g + 1).expect("non-negative")
        };
        if digits
            .get(after_idx..)
            .is_some_and(|rest| rest.iter().any(|&d| d != 0))
        {
            return Err(Error::NumericOverflow);
        }

        let mut text = String::with_capacity(48);
        if negative {
            text.push('-');
        }
        if eff_weight < 0 {
            text.push('0');
        } else {
            let int_end = usize::try_from(eff_weight).expect("non-negative");
            for g in 0..=int_end {
                let d = digits.get(g).copied().unwrap_or(0);
                if g == 0 {
                    let _ = write!(text, "{d}");
                } else {
                    let _ = write!(text, "{d:04}");
                }
            }
        }
        if scale > 0 {
            text.push('.');
            let mut frac = String::with_capacity(frac_groups * 4);
            for k in 1..=i32::try_from(frac_groups).expect("<= 10") {
                let g = eff_weight + k;
                let d = if g >= 0 {
                    digits
                        .get(usize::try_from(g).expect("non-negative"))
                        .copied()
                        .unwrap_or(0)
                } else {
                    0
                };
                let _ = write!(frac, "{d:04}");
            }
            if frac[usize::from(scale)..].bytes().any(|b| b != b'0') {
                return Err(Error::NumericOverflow);
            }
            text.push_str(&frac[..usize::from(scale)]);
        }

        Decimal::parse(&text, scale).map_err(|_| Error::NumericOverflow)
    }

    /// Rescales this decimal to `target_scale` without loss of precision (widening with trailing
    /// zeros when `target_scale > self.scale`, or trimming exact trailing zeros when
    /// `target_scale < self.scale`; docs/internals/sql-and-types.md).
    ///
    /// # Errors
    ///
    /// Returns `InvalidValue` if `target_scale > 38`, if narrowing would discard non-zero
    /// fractional digits, or if widening overflows 38 decimal digits.
    pub fn rescale(self, target_scale: u8) -> Result<Decimal> {
        if target_scale == self.scale {
            return Ok(self);
        }
        if target_scale > MAX_DECIMAL_PRECISION {
            return Err(invalid_value(format!(
                "cannot rescale decimal {self} from scale {} to scale {target_scale}",
                self.scale
            )));
        }
        let u = self.units();
        if target_scale < self.scale {
            let delta = usize::from(self.scale - target_scale);
            let factor = POW10[delta];
            if u % factor != 0 {
                return Err(invalid_value(format!(
                    "cannot rescale decimal {self} from scale {} to scale {target_scale} without loss",
                    self.scale
                )));
            }
            return Decimal::new(u / factor, target_scale);
        }
        let delta = usize::from(target_scale - self.scale);
        let factor = POW10[delta];
        let units = u.checked_mul(factor).ok_or_else(|| {
            invalid_value(format!(
                "decimal {self} overflows {MAX_DECIMAL_PRECISION} digits when rescaled to scale {target_scale}"
            ))
        })?;
        Decimal::new(units, target_scale)
    }

    /// Rescales this decimal to `target_scale`, widening with trailing zeros when
    /// `target_scale > self.scale` or rounding half away from zero when `target_scale < self.scale`
    /// (`docs/internals/sql-and-types.md`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::NumericOverflow`] if `target_scale > 38` or the rescaled value exceeds 38
    /// decimal digits.
    pub fn round_to_scale(self, target_scale: u8) -> Result<Decimal> {
        if target_scale > MAX_DECIMAL_PRECISION {
            return Err(Error::NumericOverflow);
        }
        if target_scale == self.scale {
            return Ok(self);
        }
        if target_scale > self.scale {
            self.rescale(target_scale)
                .map_err(|_| Error::NumericOverflow)
        } else {
            self.round(i64::from(target_scale))
        }
    }

    /// Exact numerical comparison of two [`Decimal`] values of arbitrary scales (`0..=38`)
    /// without intermediate overflow (`docs/internals/sql-and-types.md`).
    pub fn cmp_mixed(self, other: Decimal) -> core::cmp::Ordering {
        let a_u = self.units();
        let b_u = other.units();
        if self.scale == other.scale {
            return a_u.cmp(&b_u);
        }
        let sign_ord = a_u.signum().cmp(&b_u.signum());
        if sign_ord.is_ne() {
            return sign_ord;
        }
        let div_a = POW10[usize::from(self.scale)];
        let div_b = POW10[usize::from(other.scale)];
        let int_ord = (a_u / div_a).cmp(&(b_u / div_b));
        if int_ord.is_ne() {
            return int_ord;
        }
        let max_s = self.scale.max(other.scale);
        // `|frac| < 10^s`, so scaling to `max_s <= 38` stays strictly below `10^38 < i128::MAX`.
        let frac_a = (a_u % div_a) * POW10[usize::from(max_s - self.scale)];
        let frac_b = (b_u % div_b) * POW10[usize::from(max_s - other.scale)];
        frac_a.cmp(&frac_b)
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let u = self.units();
        let sign = if u < 0 { "-" } else { "" };
        let abs = u.unsigned_abs();
        if self.scale == 0 {
            return write!(f, "{sign}{abs}");
        }
        let width = usize::from(self.scale);
        let Some(div) = POW10.get(width) else {
            // A scale above 38, which only `Value::from_physical` builds for an invalid type:
            // every `i128` is below `10^39`, so the integer part is 0.
            return write!(f, "{sign}0.{abs:0width$}");
        };
        let div = div.unsigned_abs();
        write!(f, "{sign}{}.{:0width$}", abs / div, abs % div)
    }
}
