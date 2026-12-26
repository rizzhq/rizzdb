//! Data types and everything type-specific (ADR-0026: the one type-dispatch point).
//!
//! `DataType`, its physical mapping, the checks of values against a type, the type predicates,
//! the aggregate result types and finishers, and parsing and display of `Decimal`, `Date`, and
//! `Timestamp`. Every other module dispatches on [`PhysicalType`] (or [`Physical`]) or calls
//! these functions; outside this file and `value.rs` (the `Value` definition) no non-test code
//! names a `Decimal`, `Date` or `Timestamp` variant (ADR-0026 decision 3,
//! `cargo xtask check-disallowed`).

use std::fmt;

use crate::error::{Error, Result};
use crate::value::{F32, F64, Json, Value};

/// The largest precision of a narrow [`DataType::Decimal`] stored physically as `i64` (18 digits;
/// `ADR-0026`).
pub const MAX_NARROW_DECIMAL_PRECISION: u8 = 18;

/// The largest precision of a [`DataType::Decimal`] (an `i128` holds 38 decimal digits;
/// `ADR-0026`).
pub const MAX_DECIMAL_PRECISION: u8 = 38;

/// `10^p` for `p` in `0..=38`.
const POW10: [i128; 39] = {
    let mut t = [1i128; 39];
    let mut i = 1;
    while i < 39 {
        t[i] = t[i - 1] * 10;
        i += 1;
    }
    t
};

/// The largest magnitude of a narrow decimal of 18 digits: `10^18 − 1`.
const MAX_NARROW_UNITS: i64 = 999_999_999_999_999_999;

/// The largest magnitude of a decimal of 38 digits: `10^38 − 1`.
const MAX_UNITS: i128 = POW10[MAX_DECIMAL_PRECISION as usize] - 1;

/// The largest magnitude of a value of `Decimal(precision, scale)`: `10^precision − 1`;
/// `None` for an invalid type (`precision` outside `1..=38` or `scale > precision`), which
/// the variant's public fields let a caller build. Total.
const fn max_units(precision: u8, scale: u8) -> Option<i128> {
    if precision >= 1 && precision <= MAX_DECIMAL_PRECISION && scale <= precision {
        Some(POW10[precision as usize] - 1)
    } else {
        None
    }
}

/// Column data types (ADR-0010; ADR-0026 adds `Decimal`, `Date`, `Timestamp`, `Int16`, `Int32`,
/// and `Float32`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DataType {
    /// 16-bit signed integer (`SMALLINT` / `INT2`).
    Int16,
    /// 32-bit signed integer (`INT` / `INTEGER` / `INT4`).
    Int32,
    /// 64-bit signed integer (`BIGINT` / `INT8`).
    Int64,
    /// 32-bit float, canonicalized (`REAL` / `FLOAT4`).
    Float32,
    /// 64-bit float, canonicalized (`DOUBLE PRECISION` / `FLOAT8`).
    Float64,
    /// Boolean.
    Bool,
    /// UTF-8 text.
    Text,
    /// Normalized JSON.
    Json,
    /// An exact decimal `units × 10^-scale` with at most `precision` digits
    /// (`1 ≤ precision ≤ 38`, `scale ≤ precision`); built with [`DataType::decimal`].
    Decimal {
        /// Total number of decimal digits.
        precision: u8,
        /// Digits after the decimal point.
        scale: u8,
    },
    /// A day of the proleptic Gregorian calendar, 0001-01-01 to 9999-12-31.
    Date,
    /// Microseconds since 1970-01-01T00:00:00 without a time zone, over [`DataType::Date`]'s
    /// range.
    Timestamp,
    /// Raw binary bytes (`BLOB` / `BYTEA`).
    Bytes,
    /// RFC 4122 128-bit universally unique identifier (`UUID`, OID 2950).
    Uuid,
    /// UTC-normalized microseconds since 1970-01-01T00:00:00Z (`TIMESTAMPTZ`, OID 1184).
    Timestamptz,
    /// PostgreSQL-compatible array (1D or multi-dimensional; dimensions stored in value/wire
    /// representation, matching PostgreSQL's single array type OID per element type).
    Array(ArrayElemType),
}

/// Scalar element type of a [`DataType::Array`] column or expression (`Copy`, keeping [`DataType`]
/// `Copy`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArrayElemType {
    /// `int2[]`
    Int16,
    /// `int4[]`
    Int32,
    /// `int8[]`
    Int64,
    /// `float4[]`
    Float32,
    /// `float8[]`
    Float64,
    /// `bool[]`
    Bool,
    /// `text[]` / `varchar[]`
    Text,
    /// `json[]`
    Json,
    /// `numeric(p, s)[]`
    Decimal {
        /// Total number of decimal digits.
        precision: u8,
        /// Digits after the decimal point.
        scale: u8,
    },
    /// `date[]`
    Date,
    /// `timestamp[]`
    Timestamp,
    /// `bytea[]`
    Bytes,
    /// `uuid[]`
    Uuid,
    /// `timestamptz[]`
    Timestamptz,
}

impl ArrayElemType {
    /// Binary `ArrayVal` element tag for `Bool` (`ADR-0104`).
    pub const TAG_BOOL: u8 = 1;
    /// Binary `ArrayVal` element tag for `Int16`.
    pub const TAG_INT16: u8 = 2;
    /// Binary `ArrayVal` element tag for `Int32`.
    pub const TAG_INT32: u8 = 3;
    /// Binary `ArrayVal` element tag for `Int64`.
    pub const TAG_INT64: u8 = 4;
    /// Binary `ArrayVal` element tag for `Float32`.
    pub const TAG_FLOAT32: u8 = 5;
    /// Binary `ArrayVal` element tag for `Float64`.
    pub const TAG_FLOAT64: u8 = 6;
    /// Binary `ArrayVal` element tag for `Text`.
    pub const TAG_TEXT: u8 = 7;
    /// Binary `ArrayVal` element tag for `Json`.
    pub const TAG_JSON: u8 = 8;
    /// Binary `ArrayVal` element tag for `Decimal`.
    pub const TAG_DECIMAL: u8 = 9;
    /// Binary `ArrayVal` element tag for `Date`.
    pub const TAG_DATE: u8 = 10;
    /// Binary `ArrayVal` element tag for `Timestamp`.
    pub const TAG_TIMESTAMP: u8 = 11;
    /// Binary `ArrayVal` element tag for `Timestamptz`.
    pub const TAG_TIMESTAMPTZ: u8 = 12;
    /// Binary `ArrayVal` element tag for `Bytes`.
    pub const TAG_BYTES: u8 = 13;
    /// Binary `ArrayVal` element tag for `Uuid`.
    pub const TAG_UUID: u8 = 14;

    /// Returns the compact 1-byte element tag stored in [`crate::ArrayVal`] headers (`ADR-0104`).
    #[inline]
    #[must_use]
    pub const fn tag(self) -> u8 {
        match self {
            Self::Bool => Self::TAG_BOOL,
            Self::Int16 => Self::TAG_INT16,
            Self::Int32 => Self::TAG_INT32,
            Self::Int64 => Self::TAG_INT64,
            Self::Float32 => Self::TAG_FLOAT32,
            Self::Float64 => Self::TAG_FLOAT64,
            Self::Text => Self::TAG_TEXT,
            Self::Json => Self::TAG_JSON,
            Self::Decimal { .. } => Self::TAG_DECIMAL,
            Self::Date => Self::TAG_DATE,
            Self::Timestamp => Self::TAG_TIMESTAMP,
            Self::Timestamptz => Self::TAG_TIMESTAMPTZ,
            Self::Bytes => Self::TAG_BYTES,
            Self::Uuid => Self::TAG_UUID,
        }
    }

    /// Decodes a 1-byte element tag from [`crate::ArrayVal`] headers (`ADR-0104`).
    #[inline]
    #[must_use]
    pub const fn from_tag(tag: u8) -> Option<Self> {
        Some(match tag {
            Self::TAG_BOOL => Self::Bool,
            Self::TAG_INT16 => Self::Int16,
            Self::TAG_INT32 => Self::Int32,
            Self::TAG_INT64 => Self::Int64,
            Self::TAG_FLOAT32 => Self::Float32,
            Self::TAG_FLOAT64 => Self::Float64,
            Self::TAG_TEXT => Self::Text,
            Self::TAG_JSON => Self::Json,
            Self::TAG_DECIMAL => Self::Decimal {
                precision: 38,
                scale: 0,
            },
            Self::TAG_DATE => Self::Date,
            Self::TAG_TIMESTAMP => Self::Timestamp,
            Self::TAG_TIMESTAMPTZ => Self::Timestamptz,
            Self::TAG_BYTES => Self::Bytes,
            Self::TAG_UUID => Self::Uuid,
            _ => return None,
        })
    }

    /// Converts a scalar [`DataType`] to an [`ArrayElemType`], or `None` if already an array.
    #[inline]
    pub const fn from_data_type(dt: DataType) -> Option<Self> {
        match dt {
            DataType::Int16 => Some(Self::Int16),
            DataType::Int32 => Some(Self::Int32),
            DataType::Int64 => Some(Self::Int64),
            DataType::Float32 => Some(Self::Float32),
            DataType::Float64 => Some(Self::Float64),
            DataType::Bool => Some(Self::Bool),
            DataType::Text => Some(Self::Text),
            DataType::Json => Some(Self::Json),
            DataType::Decimal { precision, scale } => Some(Self::Decimal { precision, scale }),
            DataType::Date => Some(Self::Date),
            DataType::Timestamp => Some(Self::Timestamp),
            DataType::Bytes => Some(Self::Bytes),
            DataType::Uuid => Some(Self::Uuid),
            DataType::Timestamptz => Some(Self::Timestamptz),
            DataType::Array(_) => None,
        }
    }

    /// Converts this element type back to its scalar [`DataType`].
    #[inline]
    pub const fn to_data_type(self) -> DataType {
        match self {
            Self::Int16 => DataType::Int16,
            Self::Int32 => DataType::Int32,
            Self::Int64 => DataType::Int64,
            Self::Float32 => DataType::Float32,
            Self::Float64 => DataType::Float64,
            Self::Bool => DataType::Bool,
            Self::Text => DataType::Text,
            Self::Json => DataType::Json,
            Self::Decimal { precision, scale } => DataType::Decimal { precision, scale },
            Self::Date => DataType::Date,
            Self::Timestamp => DataType::Timestamp,
            Self::Bytes => DataType::Bytes,
            Self::Uuid => DataType::Uuid,
            Self::Timestamptz => DataType::Timestamptz,
        }
    }
}

/// The physical type of a data type (ADR-0026 decision 2): what storage, kernels and the key
/// encoding dispatch on. Physical order equals logical order for every data type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalType {
    /// `i16`: `Int16`.
    I16,
    /// `i32`: `Int32`.
    I32,
    /// `i64`: `Int64`, narrow `Decimal` (`p ≤ 18` units), `Date` (days), `Timestamp`/`Timestamptz` (microseconds).
    I64,
    /// `i128`: wide `Decimal` (`19 ≤ p ≤ 38` units), `Uuid`.
    I128,
    /// Canonical `f32`.
    F32,
    /// Canonical `f64`.
    F64,
    /// Boolean.
    Bool,
    /// UTF-8 text.
    Text,
    /// Normalized JSON.
    Json,
    /// Raw binary bytes.
    Bytes,
    /// Compact binary PostgreSQL array (`ADR-0104`).
    Array,
}

/// A data type without its parameters ([`Value::kind`], [`DataType::kind`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TypeKind {
    /// [`DataType::Int16`].
    Int16,
    /// [`DataType::Int32`].
    Int32,
    /// [`DataType::Int64`].
    Int64,
    /// [`DataType::Float32`].
    Float32,
    /// [`DataType::Float64`].
    Float64,
    /// [`DataType::Bool`].
    Bool,
    /// [`DataType::Text`].
    Text,
    /// [`DataType::Json`].
    Json,
    /// [`DataType::Decimal`] of any precision and scale.
    Decimal,
    /// [`DataType::Date`].
    Date,
    /// [`DataType::Timestamp`].
    Timestamp,
    /// [`DataType::Timestamptz`].
    Timestamptz,
    /// [`DataType::Bytes`].
    Bytes,
    /// [`DataType::Uuid`].
    Uuid,
    /// [`DataType::Array`].
    Array,
}

/// A borrowed physical value ([`Value::physical`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Physical<'a> {
    /// NULL.
    Null,
    /// A 16-bit signed integer ([`PhysicalType::I16`]).
    I16(i16),
    /// A 32-bit signed integer ([`PhysicalType::I32`]).
    I32(i32),
    /// The integer of an [`PhysicalType::I64`] type.
    I64(i64),
    /// The integer of a [`PhysicalType::I128`] type.
    I128(i128),
    /// A 32-bit float.
    F32(F32),
    /// A 64-bit float.
    F64(F64),
    /// A boolean.
    Bool(bool),
    /// Text.
    Text(&'a str),
    /// JSON.
    Json(&'a Json),
    /// Raw binary bytes.
    Bytes(&'a [u8]),
    /// Compact binary array (`ADR-0104`).
    Array(&'a crate::array_val::ArrayVal),
}

/// An exact decimal value: `units × 10^-scale`, at most 38 digits (ADR-0026).
///
/// Stored as `(scale, units_ne_bytes)` with 1-byte alignment (`size_of::<Decimal>() == 17`) so
/// `Value` stays 24 bytes instead of doubling to 48 bytes from `i128`'s 16-byte alignment.
/// Ordering compares `scale` first, then signed `units`: values of one scale order numerically.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Decimal {
    scale: u8,
    units: [u8; 16],
}

impl fmt::Debug for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decimal")
            .field("scale", &self.scale)
            .field("units", &self.units())
            .finish()
    }
}

impl Decimal {
    /// Canonical `(scale, units)` with trailing fractional zeros stripped so numerically equal
    /// decimals (`1.0`, `1.00`, `1`) share identical equality and hash keys (`0.00 -> (0, 0)`).
    #[inline]
    pub fn canonical_key(self) -> (u8, i128) {
        let mut units = self.units();
        let mut scale = self.scale;
        if units == 0 {
            return (0, 0);
        }
        while scale > 0 && units % 10 == 0 {
            units /= 10;
            scale -= 1;
        }
        (scale, units)
    }
}

impl PartialOrd for Decimal {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Decimal {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.scale, self.units()).cmp(&(other.scale, other.units()))
    }
}

/// A date: days since 1970-01-01 (proleptic Gregorian), 0001-01-01 to 9999-12-31.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date(i32);

/// A timestamp: microseconds since 1970-01-01T00:00:00 (no time zone), over [`Date`]'s range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimestampMicros(i64);

fn invalid_value(message: impl Into<String>) -> Error {
    Error::InvalidValue {
        message: message.into(),
    }
}

fn decode_utf8_no_nul<'a>(bytes: &'a [u8], context: &str) -> Result<&'a str> {
    if bytes.contains(&0) {
        return Err(Error::InvalidEncoding {
            message: format!("invalid byte sequence for encoding \"UTF8\" in {context}: 0x00"),
        });
    }
    std::str::from_utf8(bytes).map_err(|e| Error::InvalidEncoding {
        message: format!("invalid byte sequence for encoding \"UTF8\" in {context}: {e}"),
    })
}

/// Days from 1970-01-01 to `y-m-d` (Howard Hinnant's `days_from_civil`; any month and day in
/// range).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of `z` days from 1970-01-01 (Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        y,
        u32::try_from(m).expect("month in 1..=12"),
        u32::try_from(d).expect("day in 1..=31"),
    )
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if is_leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Fewest fractional digits of a decimal quotient (PostgreSQL's `NUMERIC_MIN_SIG_DIGITS`),
/// fixed per expression so every quotient of one expression has one scale (ADR-0026).
pub const MIN_DIV_SCALE: u8 = 16;

/// Binary arithmetic operator for [`Value::eval_numeric_arith`] (ADR-0026 type dispatch).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumericOp {
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
    /// `%`
    Rem,
}

const MAX_UNITS_U128: u128 = MAX_UNITS as u128;

/// Divides `num` by positive `den`, rounding half away from zero without intermediate overflow.
#[inline]
fn div_round_half_away(num: i128, den: i128) -> i128 {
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
const fn mul_u128_wide(a: u128, b: u128) -> (u128, u128) {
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
fn div_rem_u256_by_u128(hi: u128, lo: u128, den: u128) -> (u128, u128, u128) {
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
fn u256_add(a: (u128, u128), b: (u128, u128)) -> (u128, u128) {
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
/// RizzDB's 38-digit decimal scale budget (`ADR-0026`).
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
fn div_u256_decimal(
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
    fn from_raw(scale: u8, units: i128) -> Self {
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
            .unwrap_or_else(|_| u as f64 / 10_f64.powi(i32::from(scale)))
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
            .chain(std::iter::repeat(b'0'))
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
    /// (`ADR-0026`).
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
            .chain(std::iter::repeat(b'0'))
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
    /// precision loss (`ADR-0026`).
    ///
    /// # Errors
    ///
    /// `InvalidValue` for malformed text or literals exceeding 38 significant decimal digits.
    pub fn parse_untyped(text: &str) -> Result<Decimal> {
        Self::parse_untyped_signed(text, false)
    }

    /// Parses an untyped SQL fixed-point decimal literal, optionally negating the sign without
    /// allocating a temporary string (`ADR-0026`).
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
    /// (used only by `SUM`, ADR-0026 decision 5).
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
    /// intermediate math (`ADR-0026`).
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
    /// single-step half-away-from-zero rounding (`ADR-0026`).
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
    /// of one expression has the scale [`DataType::arith_result`] states for it (ADR-0026).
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
    /// `count > 0`, at `out_scale` fractional digits (half away from zero; `ADR-0026`).
    fn div_i192_by_u64(lo: u128, hi: i64, scale: u8, count: u64, out_scale: u8) -> Result<Decimal> {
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
        use std::fmt::Write as _;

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
    /// `target_scale < self.scale`; ADR-0026).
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
    /// (`ADR-0026`).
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
    /// without intermediate overflow (`ADR-0026`).
    pub fn cmp_mixed(self, other: Decimal) -> std::cmp::Ordering {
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

impl Date {
    /// The first valid date, 0001-01-01.
    pub const MIN: Date = Date(-719_162);
    /// The last valid date, 9999-12-31.
    pub const MAX: Date = Date(2_932_896);

    /// The date `days` after 1970-01-01.
    ///
    /// # Errors
    ///
    /// `InvalidValue` outside 0001-01-01..=9999-12-31.
    pub fn from_days(days: i32) -> Result<Date> {
        if (Self::MIN.0..=Self::MAX.0).contains(&days) {
            Ok(Date(days))
        } else {
            Err(invalid_value(format!("date {days} days out of range")))
        }
    }

    /// The civil date `y-m-d`.
    ///
    /// # Errors
    ///
    /// `InvalidValue` for a year outside 1..=9999 or a month or day that does not exist.
    pub fn from_ymd(y: i32, m: u32, d: u32) -> Result<Date> {
        let y64 = i64::from(y);
        if !(1..=9999).contains(&y) || !(1..=12).contains(&m) || d == 0 || d > days_in_month(y64, m)
        {
            return Err(Error::DatetimeFieldOverflow {
                message: format!("{y:04}-{m:02}-{d:02} is not a date"),
            });
        }
        let days = days_from_civil(y64, i64::from(m), i64::from(d));
        Date::from_days(i32::try_from(days).expect("in range"))
    }

    /// Days since 1970-01-01.
    pub fn days(self) -> i32 {
        self.0
    }

    /// Promotes this civil date to midnight (`00:00:00.000000`) [`TimestampMicros`].
    pub const fn to_timestamp_micros(self) -> TimestampMicros {
        TimestampMicros(self.0 as i64 * MICROS_PER_DAY)
    }

    /// The civil year, month and day.
    pub fn ymd(self) -> (i32, u32, u32) {
        let (y, m, d) = civil_from_days(i64::from(self.0));
        (i32::try_from(y).expect("year in 1..=9999"), m, d)
    }

    /// Parses `YYYY-MM-DD`.
    ///
    /// # Errors
    ///
    /// `InvalidDatetimeFormat` for syntax mismatch or `DatetimeFieldOverflow` for an out-of-range date.
    pub fn parse(text: &str) -> Result<Date> {
        let bad = || Error::InvalidDatetimeFormat {
            message: format!("{text:?} is not a date (YYYY-MM-DD)"),
        };
        let b = text.as_bytes();
        if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
            return Err(bad());
        }
        let num = |s: &str| -> Result<u32> {
            if s.bytes().all(|c| c.is_ascii_digit()) {
                s.parse().map_err(|_| bad())
            } else {
                Err(bad())
            }
        };
        let y = i32::try_from(num(&text[..4])?).map_err(|_| bad())?;
        Date::from_ymd(y, num(&text[5..7])?, num(&text[8..10])?)
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (y, m, d) = self.ymd();
        write!(f, "{y:04}-{m:02}-{d:02}")
    }
}

impl TimestampMicros {
    /// The first valid timestamp, 0001-01-01T00:00:00.
    pub const MIN: TimestampMicros = TimestampMicros(-719_162 * MICROS_PER_DAY);
    /// The last valid timestamp, 9999-12-31T23:59:59.999999.
    pub const MAX: TimestampMicros = TimestampMicros(2_932_897 * MICROS_PER_DAY - 1);

    /// The timestamp `micros` after 1970-01-01T00:00:00.
    ///
    /// # Errors
    ///
    /// `DatetimeFieldOverflow` outside [`TimestampMicros::MIN`]..=[`TimestampMicros::MAX`].
    pub fn from_micros(micros: i64) -> Result<TimestampMicros> {
        if (Self::MIN.0..=Self::MAX.0).contains(&micros) {
            Ok(TimestampMicros(micros))
        } else {
            Err(Error::DatetimeFieldOverflow {
                message: format!("timestamp {micros} µs out of range"),
            })
        }
    }

    /// Microseconds since 1970-01-01T00:00:00.
    pub fn micros(self) -> i64 {
        self.0
    }

    /// Parses `YYYY-MM-DD[T| ]HH:MM:SS` with an optional fraction of 1 to 6 digits and optional
    /// UTC timezone suffix (`Z`, `+00:00`, `+0000`, `+00`).
    ///
    /// # Errors
    ///
    /// `InvalidDatetimeFormat` for syntax mismatch or `DatetimeFieldOverflow` for an out-of-range
    /// calendar date or clock field.
    pub fn parse(text: &str) -> Result<TimestampMicros> {
        let bad = || Error::InvalidDatetimeFormat {
            message: format!(
                "{text:?} is not a timestamp (YYYY-MM-DD[T| ]HH:MM:SS[.ffffff][Z|+00:00])"
            ),
        };
        let (date, raw_time) = text
            .split_once('T')
            .or_else(|| text.split_once('t'))
            .or_else(|| text.split_once(' '))
            .ok_or_else(bad)?;
        let date = Date::parse(date)?;
        let time = raw_time
            .strip_suffix('Z')
            .or_else(|| raw_time.strip_suffix('z'))
            .or_else(|| raw_time.strip_suffix("+00:00"))
            .or_else(|| raw_time.strip_suffix("+0000"))
            .or_else(|| raw_time.strip_suffix("+00"))
            .or_else(|| raw_time.strip_suffix("-00:00"))
            .or_else(|| raw_time.strip_suffix("-0000"))
            .or_else(|| raw_time.strip_suffix("-00"))
            .unwrap_or(raw_time);
        let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
        let b = hms.as_bytes();
        if b.len() != 8 || b[2] != b':' || b[5] != b':' {
            return Err(bad());
        }
        let num = |s: &str| -> Result<i64> {
            if !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) {
                s.parse().map_err(|_| bad())
            } else {
                Err(bad())
            }
        };
        let (h, mi, s) = (num(&hms[..2])?, num(&hms[3..5])?, num(&hms[6..8])?);
        if time.contains('.') && !(1..=6).contains(&frac.len()) {
            return Err(bad());
        }
        if h > 23 || mi > 59 || s > 59 {
            return Err(Error::DatetimeFieldOverflow {
                message: format!("{text:?}: time field value out of range"),
            });
        }
        let us = if frac.is_empty() {
            0
        } else {
            num(frac)? * (POW10[6 - frac.len()] as i64)
        };
        let micros =
            i64::from(date.days()) * MICROS_PER_DAY + ((h * 60 + mi) * 60 + s) * 1_000_000 + us;
        TimestampMicros::from_micros(micros)
    }

    /// Truncates this timestamp to the requested SQL `DATE_TRUNC` precision.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`] for an unrecognized field, or [`Error::InvalidValue`] if
    /// truncation moves before `0001-01-01`.
    pub fn date_trunc(self, field: &str) -> Result<TimestampMicros> {
        let days = self.0.div_euclid(MICROS_PER_DAY);
        let date = Date(i32::try_from(days).expect("in range"));
        let (year, month, _) = date.ymd();
        let isodow = (days + 3).rem_euclid(7) + 1;
        let trunc_date = |y: i32, m: u32, d: u32| -> Result<TimestampMicros> {
            let dt = Date::from_ymd(y, m, d)?;
            TimestampMicros::from_micros(i64::from(dt.days()) * MICROS_PER_DAY)
        };
        match field.to_ascii_lowercase().as_str() {
            "microsecond" | "microseconds" => Ok(self),
            "millisecond" | "milliseconds" => {
                TimestampMicros::from_micros(self.0.div_euclid(1_000) * 1_000)
            }
            "second" | "seconds" => {
                TimestampMicros::from_micros(self.0.div_euclid(1_000_000) * 1_000_000)
            }
            "minute" | "minutes" => {
                TimestampMicros::from_micros(self.0.div_euclid(60_000_000) * 60_000_000)
            }
            "hour" | "hours" => {
                TimestampMicros::from_micros(self.0.div_euclid(3_600_000_000) * 3_600_000_000)
            }
            "day" | "days" => TimestampMicros::from_micros(days * MICROS_PER_DAY),
            "week" | "weeks" => {
                let monday = days - (isodow - 1);
                let dt =
                    Date::from_days(i32::try_from(monday).map_err(|_| {
                        invalid_value("DATE_TRUNC('week', ...) out of date range")
                    })?)?;
                TimestampMicros::from_micros(i64::from(dt.days()) * MICROS_PER_DAY)
            }
            "month" | "months" => trunc_date(year, month, 1),
            "quarter" | "quarters" => trunc_date(year, ((month - 1) / 3) * 3 + 1, 1),
            "year" | "years" => trunc_date(year, 1, 1),
            "decade" | "decades" => trunc_date(((year / 10) * 10).max(1), 1, 1),
            "century" | "centuries" => trunc_date(((year - 1) / 100) * 100 + 1, 1, 1),
            "millennium" | "millennia" | "millenniums" => {
                trunc_date(((year - 1) / 1000) * 1000 + 1, 1, 1)
            }
            _ => Err(Error::InvalidQuery {
                message: format!("unsupported DATE_TRUNC field {field:?}"),
            }),
        }
    }

    /// Extracts a SQL `EXTRACT` / `DATE_PART` field from this timestamp as `f64`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`] for an unrecognized field name.
    #[allow(clippy::cast_precision_loss)]
    pub fn extract_field(self, field: &str) -> Result<f64> {
        let days = self.0.div_euclid(MICROS_PER_DAY);
        let of_day = self.0.rem_euclid(MICROS_PER_DAY);
        let date = Date(i32::try_from(days).expect("in range"));
        let (year, month, day) = date.ymd();
        let hour = of_day / 3_600_000_000;
        let minute = (of_day / 60_000_000) % 60;
        let second = (of_day / 1_000_000) % 60;
        let micro = of_day % 1_000_000;
        let dow = (days + 4).rem_euclid(7);
        let isodow = (days + 3).rem_euclid(7) + 1;
        let doy = days - days_from_civil(i64::from(year), 1, 1) + 1;
        let thu_days = days + (4 - isodow);
        let (thu_year, _, _) = civil_from_days(thu_days);
        let iso_week = (thu_days - days_from_civil(thu_year, 1, 1)) / 7 + 1;

        Ok(match field.to_ascii_lowercase().as_str() {
            "year" | "years" => f64::from(year),
            "quarter" | "quarters" => f64::from((month - 1) / 3 + 1),
            "month" | "months" => f64::from(month),
            "week" | "weeks" => iso_week as f64,
            "day" | "days" => f64::from(day),
            "doy" => doy as f64,
            "dow" => dow as f64,
            "isodow" => isodow as f64,
            "hour" | "hours" => hour as f64,
            "minute" | "minutes" => minute as f64,
            "second" | "seconds" => (second as f64) + (micro as f64) / 1_000_000.0,
            "millisecond" | "milliseconds" => (second as f64) * 1_000.0 + (micro as f64) / 1_000.0,
            "microsecond" | "microseconds" => (second as f64) * 1_000_000.0 + (micro as f64),
            "epoch" => (self.0 as f64) / 1_000_000.0,
            _ => {
                return Err(Error::InvalidQuery {
                    message: format!("unsupported EXTRACT/DATE_PART field {field:?}"),
                });
            }
        })
    }
}

impl TimestampMicros {
    /// Parses a PostgreSQL timestamp string, accepting both full timestamps and date-only
    /// `YYYY-MM-DD` strings (promoted to `00:00:00`).
    pub fn parse_pg(text: &str) -> Result<TimestampMicros> {
        let trimmed = text.trim();
        if !trimmed.contains(['T', 't', ' '])
            && let Ok(d) = Date::parse(trimmed)
        {
            return TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY);
        }
        Self::parse(trimmed)
    }

    /// Formats this timestamp in PostgreSQL text format (`YYYY-MM-DD HH:MM:SS[.ffffff]`).
    pub fn format_pg(&self) -> String {
        let days = self.0.div_euclid(MICROS_PER_DAY);
        let of_day = self.0.rem_euclid(MICROS_PER_DAY);
        let date = Date(i32::try_from(days).expect("in range"));
        let (secs, us) = (of_day / 1_000_000, of_day % 1_000_000);
        if us != 0 {
            format!(
                "{date} {:02}:{:02}:{:02}.{us:06}",
                secs / 3600,
                secs / 60 % 60,
                secs % 60
            )
        } else {
            format!(
                "{date} {:02}:{:02}:{:02}",
                secs / 3600,
                secs / 60 % 60,
                secs % 60
            )
        }
    }

    /// Parses a PostgreSQL `TIMESTAMPTZ` string with optional timezone offset (`Z`, `UTC`, `GMT`,
    /// `±HH`, `±HH:MM`, `±HHMM`, `±HH:MM:SS`, `±HHMMSS`), normalizing to UTC microseconds.
    pub fn parse_pg_tz(text: &str) -> Result<TimestampMicros> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidDatetimeFormat {
                message: "invalid input syntax for type timestamp with time zone: \"\"".to_owned(),
            });
        }
        let (ts_part, offset_secs) = split_tz_suffix(trimmed)?;
        let base = Self::parse_pg(ts_part.trim_end())?;
        let offset_us =
            offset_secs
                .checked_mul(1_000_000)
                .ok_or_else(|| Error::DatetimeFieldOverflow {
                    message: "timestamp with time zone offset overflow".to_owned(),
                })?;
        let utc =
            base.micros()
                .checked_sub(offset_us)
                .ok_or_else(|| Error::DatetimeFieldOverflow {
                    message: "timestamp with time zone out of range".to_owned(),
                })?;
        Self::from_micros(utc)
    }

    /// Formats this UTC timestamp in PostgreSQL `ISO, MDY` `TIMESTAMPTZ` text format
    /// (`YYYY-MM-DD HH:MM:SS[.frac]+00` with trailing fractional zeros trimmed).
    pub fn format_pg_tz(&self) -> String {
        let days = self.0.div_euclid(MICROS_PER_DAY);
        let of_day = self.0.rem_euclid(MICROS_PER_DAY);
        let date = Date(i32::try_from(days).expect("in range"));
        let (secs, us) = (of_day / 1_000_000, of_day % 1_000_000);
        if us != 0 {
            let frac = format!("{us:06}");
            let trimmed = frac.trim_end_matches('0');
            format!(
                "{date} {:02}:{:02}:{:02}.{trimmed}+00",
                secs / 3600,
                secs / 60 % 60,
                secs % 60
            )
        } else {
            format!(
                "{date} {:02}:{:02}:{:02}+00",
                secs / 3600,
                secs / 60 % 60,
                secs % 60
            )
        }
    }
}

fn split_tz_suffix(s: &str) -> Result<(&str, i64)> {
    // Strip trailing `Z`/`z` or ` UTC`/` GMT`.
    if let Some(prefix) = s.strip_suffix(['Z', 'z'])
        && !prefix.is_empty()
    {
        return Ok((prefix, 0));
    }
    let raw_bytes = s.as_bytes();
    if raw_bytes.len() > 3
        && (raw_bytes[raw_bytes.len() - 3..].eq_ignore_ascii_case(b"UTC")
            || raw_bytes[raw_bytes.len() - 3..].eq_ignore_ascii_case(b"GMT"))
        && raw_bytes[raw_bytes.len() - 4].is_ascii_whitespace()
    {
        return Ok((&s[..raw_bytes.len() - 3], 0));
    }
    // Look for `+` or `-` ONLY after the date/time separator (`T`, `t`, or space preceded by a digit).
    let bytes = s.as_bytes();
    let Some(sep_idx) = (1..bytes.len())
        .find(|&i| matches!(bytes[i], b'T' | b't' | b' ') && bytes[i - 1].is_ascii_digit())
    else {
        return Ok((s, 0));
    };
    let time_and_tz = &s[sep_idx + 1..];
    let Some(sign_rel) = time_and_tz.rfind(['+', '-']) else {
        return Ok((s, 0));
    };
    let sign = if time_and_tz.as_bytes()[sign_rel] == b'+' {
        1i64
    } else {
        -1i64
    };
    let tz_raw = &time_and_tz[sign_rel + 1..];
    let prefix = &s[..sep_idx + 1 + sign_rel];
    let bad = || Error::InvalidDatetimeFormat {
        message: format!("invalid input syntax for type timestamp with time zone: {s:?}"),
    };
    if !tz_raw.is_ascii() {
        return Err(bad());
    }
    let (h, m, sec): (i64, i64, i64) = if tz_raw.contains(':') {
        let parts: Vec<&str> = tz_raw.split(':').collect();
        match parts.as_slice() {
            [hs, ms] if hs.len() <= 2 && ms.len() == 2 => (
                hs.parse().map_err(|_| bad())?,
                ms.parse().map_err(|_| bad())?,
                0,
            ),
            [hs, ms, ss] if hs.len() <= 2 && ms.len() == 2 && ss.len() == 2 => (
                hs.parse().map_err(|_| bad())?,
                ms.parse().map_err(|_| bad())?,
                ss.parse().map_err(|_| bad())?,
            ),
            _ => return Err(bad()),
        }
    } else {
        match tz_raw.len() {
            1 | 2 => (tz_raw.parse().map_err(|_| bad())?, 0, 0),
            4 => (
                tz_raw[0..2].parse().map_err(|_| bad())?,
                tz_raw[2..4].parse().map_err(|_| bad())?,
                0,
            ),
            6 => (
                tz_raw[0..2].parse().map_err(|_| bad())?,
                tz_raw[2..4].parse().map_err(|_| bad())?,
                tz_raw[4..6].parse().map_err(|_| bad())?,
            ),
            _ => return Err(bad()),
        }
    };
    if !(0..=15).contains(&h) || !(0..60).contains(&m) || !(0..60).contains(&sec) {
        return Err(Error::DatetimeFieldOverflow {
            message: format!("time zone displacement out of range: {s:?}"),
        });
    }
    Ok((prefix, sign * (h * 3600 + m * 60 + sec)))
}

/// Parses a PostgreSQL UUID string (hyphenated, 32-hex, `{...}`, or `urn:uuid:...`) into 16 raw
/// big-endian bytes.
pub fn parse_uuid_bytes(text: &str) -> Result<[u8; 16]> {
    let bad = || invalid_value(format!("invalid input syntax for type uuid: {text:?}"));
    let mut s = text.trim();
    if let Some(inner) = s.strip_prefix('{') {
        s = inner.strip_suffix('}').ok_or_else(bad)?;
    }
    if s.len() >= 9 && s.as_bytes()[..9].eq_ignore_ascii_case(b"urn:uuid:") {
        s = &s[9..];
    }
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
        return Err(bad());
    }
    let mut nibbles = [0u8; 32];
    let mut count = 0usize;
    let mut prev_hyphen = false;
    for &b in bytes {
        if b == b'-' {
            if prev_hyphen {
                return Err(bad());
            }
            prev_hyphen = true;
            continue;
        }
        prev_hyphen = false;
        let nib = hex_nibble(b).ok_or_else(bad)?;
        if count >= 32 {
            return Err(bad());
        }
        nibbles[count] = nib;
        count += 1;
    }
    if count != 32 {
        return Err(bad());
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = (nibbles[i * 2] << 4) | nibbles[i * 2 + 1];
    }
    Ok(out)
}

/// Formats 16 UUID bytes into canonical lowercase hyphenated `8-4-4-4-12` text.
#[must_use]
pub fn format_uuid_bytes(bytes: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Parses and canonicalizes a PostgreSQL UUID literal into lowercase `8-4-4-4-12` text.
pub fn canonicalize_uuid(text: &str) -> Result<String> {
    let bytes = parse_uuid_bytes(text)?;
    Ok(format_uuid_bytes(&bytes))
}

/// Order-preserving bijection from 16 big-endian UUID bytes to `i128` (`[0x00; 16]` → `i128::MIN`,
/// `[0xff; 16]` → `i128::MAX`) so [`DataType::Uuid`] shares [`PhysicalType::I128`] columns, zone
/// maps, and memcomparable key encodings (`ADR-0026`, `ADR-0098`).
#[inline]
#[must_use]
pub const fn uuid_to_i128(bytes: [u8; 16]) -> i128 {
    (u128::from_be_bytes(bytes) ^ (1u128 << 127)).cast_signed()
}

/// Inverse of [`uuid_to_i128`].
#[inline]
#[must_use]
pub const fn i128_to_uuid(n: i128) -> [u8; 16] {
    (n.cast_unsigned() ^ (1u128 << 127)).to_be_bytes()
}

/// Formats an `f32` in PostgreSQL text format (`NaN`, `Infinity`, `-Infinity`, or decimal string).
pub fn format_pg_f32(x: f32) -> String {
    if x.is_nan() {
        "NaN".to_owned()
    } else if x.is_infinite() {
        if x.is_sign_positive() {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        }
    } else {
        x.to_string()
    }
}

/// Formats an `f64` in PostgreSQL text format (`NaN`, `Infinity`, `-Infinity`, or decimal string).
pub fn format_pg_f64(x: f64) -> String {
    if x.is_nan() {
        "NaN".to_owned()
    } else if x.is_infinite() {
        if x.is_sign_positive() {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        }
    } else {
        x.to_string()
    }
}

impl fmt::Display for TimestampMicros {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let days = self.0.div_euclid(MICROS_PER_DAY);
        let of_day = self.0.rem_euclid(MICROS_PER_DAY);
        let date = Date(i32::try_from(days).expect("in range"));
        let (secs, us) = (of_day / 1_000_000, of_day % 1_000_000);
        write!(
            f,
            "{date}T{:02}:{:02}:{:02}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        )?;
        if us != 0 {
            write!(f, ".{us:06}")?;
        }
        Ok(())
    }
}

const fn widened_decimal_precision(p: u8) -> u8 {
    if p <= MAX_NARROW_DECIMAL_PRECISION {
        MAX_NARROW_DECIMAL_PRECISION
    } else {
        MAX_DECIMAL_PRECISION
    }
}

impl DataType {
    /// Constructs `DataType::Array` for scalar element type `elem` (idempotent if already an array,
    /// matching PostgreSQL's single array type per scalar element type).
    #[inline]
    pub const fn array_of(elem: DataType) -> Option<DataType> {
        match elem {
            DataType::Array(e) => Some(DataType::Array(e)),
            other => match ArrayElemType::from_data_type(other) {
                Some(e) => Some(DataType::Array(e)),
                None => None,
            },
        }
    }

    /// Scalar element [`DataType`] if this is a [`DataType::Array`].
    #[inline]
    pub const fn array_elem(self) -> Option<DataType> {
        match self {
            DataType::Array(e) => Some(e.to_data_type()),
            _ => None,
        }
    }

    /// Whether this type is a [`DataType::Array`].
    #[inline]
    pub const fn is_array(self) -> bool {
        matches!(self, DataType::Array(_))
    }

    /// Whether this type is a calendar/clock temporal type (`Date`, `Timestamp`, or `Timestamptz`).
    #[inline]
    pub const fn is_temporal(self) -> bool {
        matches!(
            self,
            DataType::Date | DataType::Timestamp | DataType::Timestamptz
        )
    }

    /// The physical type (ADR-0026 decision 2): narrow decimals (`p ≤ 18`) use `I64`, wide
    /// decimals (`19 ≤ p ≤ 38`) and `Uuid` use `I128`, narrow integers use `I16`/`I32`, `Float32`
    /// uses `F32`.
    #[inline]
    pub const fn physical(self) -> PhysicalType {
        match self {
            DataType::Int16 => PhysicalType::I16,
            DataType::Int32 => PhysicalType::I32,
            DataType::Decimal { precision, .. } if precision > MAX_NARROW_DECIMAL_PRECISION => {
                PhysicalType::I128
            }
            DataType::Uuid => PhysicalType::I128,
            DataType::Int64
            | DataType::Decimal { .. }
            | DataType::Date
            | DataType::Timestamp
            | DataType::Timestamptz => PhysicalType::I64,
            DataType::Float32 => PhysicalType::F32,
            DataType::Float64 => PhysicalType::F64,
            DataType::Bool => PhysicalType::Bool,
            DataType::Text => PhysicalType::Text,
            DataType::Array(_) => PhysicalType::Array,
            DataType::Json => PhysicalType::Json,
            DataType::Bytes => PhysicalType::Bytes,
        }
    }

    /// For an integer-backed type (`I16`, `I32`, `I64`), the integers that are values of it,
    /// inclusive: `i16::MIN..=i16::MAX` for `Int16`, `i32::MIN..=i32::MAX` for `Int32`, all of
    /// `i64` for `Int64`, `±(10^p − 1)` units for narrow `Decimal(p, s)` (`p ≤ 18`), the day and
    /// microsecond numbers of 0001-01-01..=9999-12-31 for `Date` and `Timestamp`. `None` for
    /// other types (including wide `Decimal`s with `p > 18`) and for an invalid `Decimal`
    /// ([`DataType::is_valid`]).
    pub const fn i64_range(self) -> Option<(i64, i64)> {
        match self {
            DataType::Int16 => Some((i16::MIN as i64, i16::MAX as i64)),
            DataType::Int32 => Some((i32::MIN as i64, i32::MAX as i64)),
            DataType::Int64 => Some((i64::MIN, i64::MAX)),
            DataType::Decimal { precision, scale } if precision <= MAX_NARROW_DECIMAL_PRECISION => {
                match max_units(precision, scale) {
                    Some(m) => Some((-(m as i64), m as i64)),
                    None => None,
                }
            }
            DataType::Date => Some((Date::MIN.0 as i64, Date::MAX.0 as i64)),
            DataType::Timestamp | DataType::Timestamptz => {
                Some((TimestampMicros::MIN.0, TimestampMicros::MAX.0))
            }
            _ => None,
        }
    }

    /// For an `I128` type (wide `Decimal(p, s)` with `19 ≤ p ≤ 38`, or `Uuid`), the integers that
    /// are values of it, inclusive (`±(10^p − 1)` for wide `Decimal`, `i128::MIN..=i128::MAX` for
    /// `Uuid`). `None` for other types and for an invalid `Decimal`.
    pub const fn i128_range(self) -> Option<(i128, i128)> {
        match self {
            DataType::Decimal { precision, scale } if precision > MAX_NARROW_DECIMAL_PRECISION => {
                match max_units(precision, scale) {
                    Some(m) => Some((-m, m)),
                    None => None,
                }
            }
            DataType::Uuid => Some((i128::MIN, i128::MAX)),
            _ => None,
        }
    }

    /// The type without its parameters.
    pub const fn kind(self) -> TypeKind {
        match self {
            DataType::Int16 => TypeKind::Int16,
            DataType::Int32 => TypeKind::Int32,
            DataType::Int64 => TypeKind::Int64,
            DataType::Float32 => TypeKind::Float32,
            DataType::Float64 => TypeKind::Float64,
            DataType::Bool => TypeKind::Bool,
            DataType::Text => TypeKind::Text,
            DataType::Uuid => TypeKind::Uuid,
            DataType::Array(_) => TypeKind::Array,
            DataType::Json => TypeKind::Json,
            DataType::Decimal { .. } => TypeKind::Decimal,
            DataType::Date => TypeKind::Date,
            DataType::Timestamp => TypeKind::Timestamp,
            DataType::Timestamptz => TypeKind::Timestamptz,
            DataType::Bytes => TypeKind::Bytes,
        }
    }

    /// PostgreSQL internal short type name (`int2`, `int4`, `int8`, `float4`, `float8`, `bool`,
    /// `numeric`, ...), used for `FigureColname` default names of `CAST` expressions (`ADR-0026`,
    /// `ADR-0058`).
    pub const fn pg_short_name(self) -> &'static str {
        match self {
            DataType::Bool => "bool",
            DataType::Int16 => "int2",
            DataType::Int32 => "int4",
            DataType::Int64 => "int8",
            DataType::Float32 => "float4",
            DataType::Float64 => "float8",
            DataType::Text => "text",
            DataType::Bytes => "bytea",
            DataType::Json => "json",
            DataType::Decimal { .. } => "numeric",
            DataType::Date => "date",
            DataType::Timestamp => "timestamp",
            DataType::Uuid => "uuid",
            DataType::Timestamptz => "timestamptz",
            DataType::Array(elem) => match elem {
                ArrayElemType::Bool => "_bool",
                ArrayElemType::Int16 => "_int2",
                ArrayElemType::Int32 => "_int4",
                ArrayElemType::Int64 => "_int8",
                ArrayElemType::Float32 => "_float4",
                ArrayElemType::Float64 => "_float8",
                ArrayElemType::Text => "_text",
                ArrayElemType::Bytes => "_bytea",
                ArrayElemType::Json => "_json",
                ArrayElemType::Decimal { .. } => "_numeric",
                ArrayElemType::Date => "_date",
                ArrayElemType::Timestamp => "_timestamp",
                ArrayElemType::Uuid => "_uuid",
                ArrayElemType::Timestamptz => "_timestamptz",
            },
        }
    }

    /// The decimal type of `precision` digits, `scale` of them after the point.
    ///
    /// # Errors
    ///
    /// `InvalidParameterValue` (`SQLSTATE 22023`) unless `1 ≤ precision ≤ 38` and
    /// `scale ≤ precision`.
    pub fn decimal(precision: u8, scale: u8) -> Result<DataType> {
        if !(1..=MAX_DECIMAL_PRECISION).contains(&precision) || scale > precision {
            return Err(Error::InvalidParameterValue {
                message: format!(
                    "Decimal({precision}, {scale}): needs 1 ≤ p ≤ {MAX_DECIMAL_PRECISION} and s ≤ p"
                ),
            });
        }
        Ok(DataType::Decimal { precision, scale })
    }

    /// Whether the type's parameters are valid (a decoded or user-built `Decimal` has
    /// `1 ≤ precision ≤ 38` and `scale ≤ precision`; the other types have none).
    pub fn is_valid(self) -> bool {
        match self {
            DataType::Decimal { precision, scale } => DataType::decimal(precision, scale).is_ok(),
            DataType::Array(ArrayElemType::Decimal { precision, scale }) => {
                DataType::decimal(precision, scale).is_ok()
            }
            _ => true,
        }
    }

    /// Whether a non-NULL `v` is a value of this type: same kind, for decimals the column's
    /// scale and at most its precision in digits, for arrays valid PostgreSQL array syntax whose
    /// elements parse as the declared element type (dates, timestamps, and UUIDs are validated at
    /// construction). NULL: `false` (nullability is the column's rule); an invalid `Decimal`
    /// type ([`DataType::is_valid`]) admits nothing.
    #[inline]
    pub fn admits(self, v: &Value) -> bool {
        match (self, v) {
            (DataType::Int16, Value::Int16(_))
            | (DataType::Int32, Value::Int32(_))
            | (DataType::Int64, Value::Int64(_))
            | (DataType::Float32, Value::Float32(_))
            | (DataType::Float64, Value::Float64(_))
            | (DataType::Bool, Value::Bool(_))
            | (DataType::Text, Value::Text(_))
            | (DataType::Uuid, Value::Uuid(_))
            | (DataType::Json, Value::Json(_))
            | (DataType::Date, Value::Date(_))
            | (DataType::Timestamp, Value::Timestamp(_))
            | (DataType::Timestamptz, Value::Timestamptz(_))
            | (DataType::Bytes, Value::Bytes(_)) => true,
            (DataType::Array(elem), Value::Array(arr)) => arr.matches_elem_type(elem),
            (DataType::Decimal { precision, scale }, Value::Decimal(d)) => {
                max_units(precision, scale).is_some_and(|m| {
                    d.scale == scale && d.units().unsigned_abs() <= m.unsigned_abs()
                })
            }
            _ => false,
        }
    }

    /// Whether the type can be a primary-key column (ADR-0025): `Int16`, `Int32`, `Int64`,
    /// `Bool`, `Text`, `Decimal`, `Date`, `Timestamp`, `Uuid`, `Timestamptz`.
    pub fn is_key_type(self) -> bool {
        !matches!(
            self,
            DataType::Float32
                | DataType::Float64
                | DataType::Json
                | DataType::Bytes
                | DataType::Array(_)
        )
    }

    /// Whether the type can be a bitmap-index column: the key types.
    pub fn is_index_type(self) -> bool {
        self.is_key_type()
    }

    /// Whether a bitmap-index position on a column of the type can be banded (ADR-0033 decision
    /// 3): `Int16`, `Int32`, `Int64`, `Decimal`, `Date`, `Timestamp`, `Timestamptz`.
    pub fn is_bandable(self) -> bool {
        matches!(
            self,
            DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::Decimal { .. }
                | DataType::Date
                | DataType::Timestamp
                | DataType::Timestamptz
        )
    }

    /// Whether the type can be a column of an ordered index (`ADR-0029`, `ADR-0104`): the key
    /// types, `Float32`/`Float64`, and `Array(T)` where `T != Json`.
    pub fn is_ordered_index_type(self) -> bool {
        self.is_key_type()
            || matches!(self, DataType::Float32 | DataType::Float64)
            || matches!(self, DataType::Array(elem) if !matches!(elem, ArrayElemType::Json))
    }

    /// Whether values of the type have an order queries may use (`<`, `ORDER BY`, `MIN`):
    /// every type except `Json`, `Bytes`, and `Array(Json)` (`ADR-0104`).
    pub fn is_orderable(self) -> bool {
        !matches!(
            self,
            DataType::Json | DataType::Bytes | DataType::Array(ArrayElemType::Json)
        )
    }

    /// Whether values of `a` and `b` may be compared when a query is built: same kind and,
    /// for decimals, the same scale (precision is irrelevant to comparison).
    pub fn comparable(a: DataType, b: DataType) -> bool {
        match (a, b) {
            (DataType::Decimal { scale: x, .. }, DataType::Decimal { scale: y, .. }) => x == y,
            _ => a.kind() == b.kind(),
        }
    }

    /// Whether this type is a signed integer (`Int16`, `Int32`, or `Int64`).
    pub const fn is_integer(self) -> bool {
        matches!(self, DataType::Int16 | DataType::Int32 | DataType::Int64)
    }

    /// Whether this type is numeric (`Int16`, `Int32`, `Int64`, `Float32`, `Float64`, or `Decimal`).
    pub const fn is_numeric(self) -> bool {
        matches!(
            self,
            DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::Float32
                | DataType::Float64
                | DataType::Decimal { .. }
        )
    }

    /// Whether this type is fixed-point [`DataType::Decimal`] (`ADR-0026`).
    pub const fn is_decimal(self) -> bool {
        matches!(self, DataType::Decimal { .. })
    }

    /// Whether two distinct types participate in SQL mixed-type comparisons (`sql_cmp_mixed`:
    /// numeric pairs and `Date` vs `Timestamp`; `ADR-0026`).
    pub const fn is_mixed_comparable(a: DataType, b: DataType) -> bool {
        (a.is_numeric() && b.is_numeric())
            || matches!(
                (a, b),
                (DataType::Date, DataType::Timestamp | DataType::Timestamptz)
                    | (DataType::Timestamp | DataType::Timestamptz, DataType::Date)
                    | (DataType::Timestamp, DataType::Timestamptz)
                    | (DataType::Timestamptz, DataType::Timestamp)
            )
    }

    /// Whether both types are `Decimal` and `self`'s scale is at least `other`'s (`ADR-0026`).
    pub const fn decimal_scale_ge(self, other: DataType) -> bool {
        matches!(
            (self, other),
            (
                DataType::Decimal { scale: a, .. },
                DataType::Decimal { scale: b, .. }
            ) if a >= b
        )
    }

    /// Whether casting a value of `self` to `target` without a type-modifier bound is provably
    /// infallible at runtime (`ADR-0026`).
    pub const fn is_lossless_cast_to(self, target: DataType) -> bool {
        if matches!(
            (self, target),
            (
                DataType::Int16,
                DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::Float32
                    | DataType::Float64
            ) | (
                DataType::Int32,
                DataType::Int32 | DataType::Int64 | DataType::Float64
            ) | (DataType::Int64, DataType::Int64 | DataType::Float64)
                | (DataType::Float32, DataType::Float32 | DataType::Float64)
                | (DataType::Float64, DataType::Float64)
                | (DataType::Bool, DataType::Bool)
                | (DataType::Text, DataType::Text)
                | (DataType::Bytes, DataType::Bytes)
                | (DataType::Uuid, DataType::Uuid)
                | (DataType::Json, DataType::Json)
                | (DataType::Date, DataType::Date | DataType::Timestamp)
                | (DataType::Timestamp, DataType::Timestamp)
                | (DataType::Timestamptz, DataType::Timestamptz)
        ) {
            return true;
        }
        match (self, target) {
            (DataType::Int16, DataType::Decimal { precision, scale }) => {
                precision.saturating_sub(scale) >= 5
            }
            (DataType::Int32, DataType::Decimal { precision, scale }) => {
                precision.saturating_sub(scale) >= 10
            }
            (DataType::Int64, DataType::Decimal { precision, scale }) => {
                precision.saturating_sub(scale) >= 19
            }
            (
                DataType::Decimal {
                    precision: p1,
                    scale: s1,
                },
                DataType::Decimal {
                    precision: p2,
                    scale: s2,
                },
            ) => s2 >= s1 && p2.saturating_sub(s2) >= p1.saturating_sub(s1),
            _ => false,
        }
    }

    /// Common output type for two expression branches (e.g. `CASE` / `COALESCE` / `UNION`,
    /// ADR-0026): exact equality for non-numeric types, integer widening `Int16 -> Int32 -> Int64`,
    /// decimal promotion `Int* -> Decimal`, and float promotion (`Float32 + Float32 -> Float32`,
    /// `Int16 + Float32 -> Float32`, wider mixes -> `Float64`). Returns `None` for incompatible
    /// types.
    pub fn common_type(self, other: DataType) -> Option<DataType> {
        if self == other {
            return Some(self);
        }
        match (self, other) {
            (DataType::Array(a), DataType::Array(b)) => {
                let common = a.to_data_type().common_type(b.to_data_type())?;
                DataType::array_of(common)
            }
            (DataType::Int16, DataType::Int32) | (DataType::Int32, DataType::Int16) => {
                Some(DataType::Int32)
            }
            (DataType::Int16 | DataType::Int32, DataType::Int64)
            | (DataType::Int64, DataType::Int16 | DataType::Int32) => Some(DataType::Int64),
            (
                DataType::Decimal {
                    precision: p1,
                    scale: s1,
                },
                DataType::Decimal {
                    precision: p2,
                    scale: s2,
                },
            ) => {
                let scale = s1.max(s2);
                let precision = if s1 == s2 {
                    p1.max(p2)
                } else {
                    let int_digits = p1.saturating_sub(s1).max(p2.saturating_sub(s2));
                    let needed = int_digits.saturating_add(scale).min(MAX_DECIMAL_PRECISION);
                    widened_decimal_precision(needed)
                };
                Some(DataType::Decimal { precision, scale })
            }
            (int_ty, DataType::Decimal { precision, scale })
            | (DataType::Decimal { precision, scale }, int_ty)
                if int_ty.is_integer() =>
            {
                let int_width = match int_ty {
                    DataType::Int16 => 5,
                    DataType::Int32 => 10,
                    _ => 19,
                };
                let int_digits = precision.saturating_sub(scale).max(int_width);
                let needed = int_digits.saturating_add(scale).min(MAX_DECIMAL_PRECISION);
                Some(DataType::Decimal {
                    precision: widened_decimal_precision(needed),
                    scale,
                })
            }
            (DataType::Int16, DataType::Float32) | (DataType::Float32, DataType::Int16) => {
                Some(DataType::Float32)
            }
            (
                DataType::Int32 | DataType::Int64 | DataType::Decimal { .. } | DataType::Float64,
                DataType::Float32,
            )
            | (
                DataType::Float32,
                DataType::Int32 | DataType::Int64 | DataType::Decimal { .. } | DataType::Float64,
            ) => Some(DataType::Float64),
            (a, DataType::Float64) | (DataType::Float64, a) if a.is_numeric() => {
                Some(DataType::Float64)
            }
            (DataType::Date, DataType::Timestamp) | (DataType::Timestamp, DataType::Date) => {
                Some(DataType::Timestamp)
            }
            (DataType::Date | DataType::Timestamp, DataType::Timestamptz)
            | (DataType::Timestamptz, DataType::Date | DataType::Timestamp) => {
                Some(DataType::Timestamptz)
            }
            _ => None,
        }
    }

    /// Returns the scale if `self` is a `Decimal` type, or `None` otherwise (`ADR-0026`).
    #[must_use]
    pub const fn decimal_scale(self) -> Option<u8> {
        match self {
            DataType::Decimal { scale, .. } => Some(scale),
            _ => None,
        }
    }

    /// Result column [`DataType`] of `generate_series(start, stop [, step])` (`ADR-0026`).
    ///
    /// Integer-only arguments return `Int64` if any argument is `Int64`, else `Int32`. When any
    /// argument is `Decimal` (with integer or decimal siblings), returns `Decimal(38, max_scale)`
    /// so intermediate stepping preserves every argument's scale without premature precision loss.
    #[must_use]
    pub fn generate_series_type(args: &[Option<DataType>]) -> DataType {
        let mut max_dec_scale: Option<u8> = None;
        let mut all_int_or_dec = true;
        let mut has_i64 = false;
        let mut has_int = false;
        let mut first = None;
        for dt in args.iter().flatten().copied() {
            if first.is_none() {
                first = Some(dt);
            }
            match dt {
                DataType::Decimal { scale, .. } => {
                    max_dec_scale = Some(max_dec_scale.map_or(scale, |s| s.max(scale)));
                }
                DataType::Int64 => {
                    has_i64 = true;
                    has_int = true;
                }
                DataType::Int16 | DataType::Int32 => {
                    has_int = true;
                }
                _ => {
                    all_int_or_dec = false;
                }
            }
        }
        if all_int_or_dec && let Some(scale) = max_dec_scale {
            return DataType::Decimal {
                precision: MAX_DECIMAL_PRECISION,
                scale,
            };
        }
        if all_int_or_dec && has_int {
            return if has_i64 {
                DataType::Int64
            } else {
                DataType::Int32
            };
        }
        first.unwrap_or(DataType::Int64)
    }

    /// Output [`DataType`] of `self op other` (`ADR-0026`, `ADR-0058`). Integer arithmetic
    /// preserves the wider operand width (`int2 op int2 -> int2`, `int4 op int4 -> int4`,
    /// `int8 op int8 -> int8`); `float4 op float4 -> float4`, while mixed `int*`/`numeric` with
    /// `float4` widens to `float8` (matching PostgreSQL). A decimal result states the scale every
    /// value of the operation has ([`Value::eval_numeric_arith`]).
    pub fn arith_result(self, other: DataType, op: NumericOp) -> Option<DataType> {
        // PostgreSQL widens mixed integer/numeric + float4 arithmetic to float8.
        if (self == DataType::Float32 && other != DataType::Float32 && other.is_numeric())
            || (other == DataType::Float32 && self != DataType::Float32 && self.is_numeric())
        {
            return Some(DataType::Float64);
        }
        let common = self.common_type(other)?;
        let DataType::Decimal { .. } = common else {
            return common.is_numeric().then_some(common);
        };
        let ps = |t: DataType| match t {
            DataType::Decimal { precision, scale } => (precision, scale),
            DataType::Int16 => (5, 0),
            DataType::Int32 => (10, 0),
            _ => (19, 0),
        };
        let ((p1, s1), (p2, s2)) = (ps(self), ps(other));
        match op {
            NumericOp::Add | NumericOp::Sub | NumericOp::Rem => Some(common),
            NumericOp::Mul => {
                // Keep exact `s1 + s2` through `MIN_DIV_SCALE` (16), then cap at
                // `max(s1, s2, MIN_DIV_SCALE)` so chained divisions/multiplications like
                // `(10.0/4)^3` or `numeric(38,20) * numeric(38,20)` keep integer headroom
                // instead of collapsing to `Decimal(38, 38)` (ADR-0026, ADR-0099).
                let scale = s1.saturating_add(s2).min(s1.max(s2).max(MIN_DIV_SCALE));
                let precision = p1
                    .saturating_add(p2)
                    .clamp(scale.max(1), MAX_DECIMAL_PRECISION);
                Some(DataType::Decimal {
                    precision: widened_decimal_precision(precision),
                    scale,
                })
            }
            // `max(s1, s2, 16)` places whatever the precisions: a quotient whose integer part
            // needs more than the remaining digits overflows (ADR-0026).
            NumericOp::Div => {
                let scale = s1.max(s2).clamp(MIN_DIV_SCALE, MAX_DECIMAL_PRECISION);
                Some(DataType::Decimal {
                    precision: MAX_DECIMAL_PRECISION,
                    scale,
                })
            }
        }
    }

    /// Output [`DataType`] of `ROUND(x[, digits])` / `FLOOR(x)` / `CEIL(x)` (`ADR-0026`).
    pub fn round_result(self, digits: Option<i64>) -> Option<DataType> {
        match self {
            DataType::Int16 | DataType::Int32 | DataType::Int64 => Some(self),
            DataType::Float32 => Some(DataType::Float64),
            DataType::Float64 => Some(DataType::Float64),
            DataType::Decimal { precision, scale } => {
                let out_scale = match digits {
                    None => 0,
                    Some(d) if d <= 0 => 0,
                    Some(d) => u8::try_from(d).unwrap_or(scale).min(scale),
                };
                Some(DataType::Decimal {
                    precision: widened_decimal_precision(precision),
                    scale: out_scale,
                })
            }
            _ => None,
        }
    }

    /// The binding type of a literal (`None` for NULL): its kind's type, a decimal as
    /// `Decimal(18, its scale)` if it fits in 18 digits else `Decimal(38, its scale)`. Only for
    /// binding, never for a column check.
    pub fn of_literal(v: &Value) -> Option<DataType> {
        Some(match v {
            Value::Null => return None,
            Value::Bool(_) => DataType::Bool,
            Value::Int16(_) => DataType::Int16,
            Value::Int32(_) => DataType::Int32,
            Value::Int64(_) => DataType::Int64,
            Value::Float32(_) => DataType::Float32,
            Value::Float64(_) => DataType::Float64,
            Value::Text(_) => DataType::Text,
            Value::Json(_) => DataType::Json,
            Value::Decimal(d) => DataType::Decimal {
                precision: if d.scale <= MAX_NARROW_DECIMAL_PRECISION
                    && d.units().unsigned_abs() <= MAX_NARROW_UNITS as u128
                {
                    MAX_NARROW_DECIMAL_PRECISION
                } else {
                    MAX_DECIMAL_PRECISION
                },
                scale: d.scale,
            },
            Value::Date(_) => DataType::Date,
            Value::Timestamp(_) => DataType::Timestamp,
            Value::Timestamptz(_) => DataType::Timestamptz,
            Value::Bytes(_) => DataType::Bytes,
            Value::Uuid(_) => DataType::Uuid,
            Value::Array(a) => DataType::Array(a.elem_type()),
        })
    }

    /// The result type of `SUM` over the type (`ADR-0026`, `ADR-0058`): `Int16`/`Int32`/`Int64`
    /// → `Int64`, `Float32` → `Float32`, `Float64` → `Float64`, narrow `Decimal(p ≤ 18, s)` →
    /// `Decimal(18, s)`, wide `Decimal(p > 18, s)` → `Decimal(38, s)`; `None` where `SUM` is
    /// rejected.
    pub fn sum_type(self) -> Option<DataType> {
        match self {
            DataType::Int16 | DataType::Int32 | DataType::Int64 => Some(DataType::Int64),
            DataType::Float32 | DataType::Float64 => Some(self),
            DataType::Decimal { precision, scale } => Some(DataType::Decimal {
                precision: widened_decimal_precision(precision),
                scale,
            }),
            _ => None,
        }
    }

    /// The result type of `AVG` over the type: `Decimal(38, avg_scale(p, s))` for
    /// `Decimal(p, s)`, `Float64` for all integer and floating-point types; `None` where `AVG`
    /// is rejected (`ADR-0026`, `ADR-0058`).
    pub fn avg_type(self) -> Option<DataType> {
        match self {
            DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Float32
            | DataType::Float64 => Some(DataType::Float64),
            DataType::Decimal { precision, scale } => Some(DataType::Decimal {
                precision: MAX_DECIMAL_PRECISION,
                scale: avg_scale(precision, scale),
            }),
            _ => None,
        }
    }

    /// The `SUM` result from the exact `i128` sum of the physical integers of a column of this
    /// type (`Int16`/`Int32`/`Int64`: fits `i64`; narrow `Decimal(p ≤ 18, s)`: at most 18 digits
    /// as `Decimal(18, s)`; wide `Decimal(p > 18, s)`: at most 38 digits as `Decimal(38, s)`).
    ///
    /// # Errors
    ///
    /// `NumericOverflow` beyond the result type; `InvalidQuery` for a type whose `SUM` is not
    /// an integer sum.
    pub fn sum_finish(self, sum: i128) -> Result<Value> {
        match self {
            DataType::Int16 | DataType::Int32 | DataType::Int64 => i64::try_from(sum)
                .map(Value::Int64)
                .map_err(|_| Error::NumericOverflow),
            DataType::Decimal { precision, scale } => {
                let limit = if precision <= MAX_NARROW_DECIMAL_PRECISION {
                    MAX_NARROW_UNITS as u128
                } else {
                    MAX_UNITS_U128
                };
                if sum.unsigned_abs() > limit {
                    return Err(Error::NumericOverflow);
                }
                Decimal::new(sum, scale)
                    .map(Value::Decimal)
                    .map_err(|_| Error::NumericOverflow)
            }
            t => Err(Error::InvalidQuery {
                message: format!("SUM({t:?}) has no integer sum"),
            }),
        }
    }

    /// Stage-1 widened `SUM` output type for `PreAggJoin` pushdown (`ADR-0026`, `ADR-0079`):
    /// integers widen to `Decimal(38, 0)` and narrow `Decimal(p ≤ 18, s)` widens to
    /// `Decimal(38, s)` so unmatched `fact` groups and cancelling Stage-2 groups cannot trigger
    /// premature narrow overflow. Wide `Decimal(p > 18, s)` and non-integer/non-decimal types
    /// return `None`.
    pub fn pre_agg_widened_sum_type(self) -> Option<DataType> {
        match self {
            DataType::Int16 | DataType::Int32 | DataType::Int64 => Some(DataType::Decimal {
                precision: MAX_DECIMAL_PRECISION,
                scale: 0,
            }),
            DataType::Decimal { precision, scale } if precision <= MAX_NARROW_DECIMAL_PRECISION => {
                Some(DataType::Decimal {
                    precision: MAX_DECIMAL_PRECISION,
                    scale,
                })
            }
            _ => None,
        }
    }

    /// Whether this type is a wide `Decimal(p > 18, s)` that cannot widen further in Stage-1
    /// pre-aggregation without risking premature 38-digit overflow (`ADR-0026`).
    pub fn is_wide_decimal(self) -> bool {
        matches!(
            self,
            DataType::Decimal { precision, .. } if precision > MAX_NARROW_DECIMAL_PRECISION
        )
    }

    /// Finalizes a accumulated `SUM` [`Value`] against this target output type (`ADR-0026`):
    /// narrows widened integer sums to `Int64`, enforces `Decimal(18, s)` vs `Decimal(38, s)`
    /// precision bounds with [`Error::NumericOverflow`], and widens integer accumulators to
    /// `Decimal(38, 0)` when `self` is a scale-0 decimal.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NumericOverflow`] if the finalized total does not fit `self`.
    pub fn finish_sum_value(self, val: Value) -> Result<Value> {
        if val == Value::Null {
            return Ok(Value::Null);
        }
        match (self, val) {
            (DataType::Int16 | DataType::Int32 | DataType::Int64, v) => match v.as_exact_i128() {
                Some(exact) => self.sum_finish(exact),
                None => Ok(v),
            },
            (DataType::Decimal { scale, .. }, Value::Decimal(d)) => {
                let aligned = if d.scale() == scale {
                    d
                } else {
                    d.rescale(scale).map_err(|_| Error::NumericOverflow)?
                };
                self.sum_finish(aligned.units())
            }
            (DataType::Decimal { scale: 0, .. }, v) if v.as_i64().is_some() => {
                self.sum_finish(i128::from(v.as_i64().expect("integer value")))
            }
            (_, v) => Ok(v),
        }
    }

    /// Extracts the exact scaled `i128` units from a Stage-1 widened `SUM` value for this target
    /// output type (`Int64` or `Decimal(18, s)`), returning `None` if the value is incompatible
    /// (`ADR-0026`).
    pub fn widened_sum_units(self, val: &Value) -> Option<i128> {
        match (self, val) {
            (DataType::Int16 | DataType::Int32 | DataType::Int64, v) => v.as_exact_i128(),
            (DataType::Decimal { scale, .. }, Value::Decimal(d)) => {
                if d.scale() == scale {
                    Some(d.units())
                } else {
                    d.rescale(scale).ok().map(Decimal::units)
                }
            }
            _ => None,
        }
    }

    /// The `AVG` result (`Float64`) from the exact `i128` sum and the count: one conversion of
    /// the sum, divided once by `count` or, for `Decimal(_, s)`, by `count × 10^s` (computed
    /// exactly in `u128` when it fits, else in `f64`).
    pub fn avg_finish(self, sum: i128, count: u64) -> f64 {
        let divisor = match self {
            DataType::Decimal { scale, .. } => match POW10.get(usize::from(scale)) {
                Some(p) => match u128::from(count).checked_mul(p.unsigned_abs()) {
                    Some(d) => d,
                    #[allow(clippy::cast_precision_loss)]
                    None => return sum as f64 / (count as f64 * (p.unsigned_abs() as f64)),
                },
                // The scale of an invalid type (above 38): the same quotient in `f64`.
                #[allow(clippy::cast_precision_loss)]
                None => return sum as f64 / (count as f64 * 10f64.powi(i32::from(scale))),
            },
            _ => u128::from(count),
        };
        #[allow(clippy::cast_precision_loss)]
        {
            sum as f64 / divisor as f64
        }
    }

    /// The `AVG` result (`Float64`) from an exact 192-bit signed two's-complement sum
    /// (`hi * 2^128 + lo`) and the count: delegates to [`Self::avg_finish`] whenever the sum
    /// fits in `i128`, and converts the exact 192-bit total once otherwise (`ADR-0026`).
    #[allow(clippy::cast_precision_loss)]
    pub fn avg_finish_i192(self, lo: u128, hi: i64, count: u64) -> f64 {
        let signed = lo.cast_signed();
        if (hi == 0 && signed >= 0) || (hi == -1 && signed < 0) {
            return self.avg_finish(signed, count);
        }
        // `2^128` is exact in IEEE-754 f64.
        const TWO_128: f64 = 340_282_366_920_938_463_463_374_607_431_768_211_456.0;
        let sum_f = (hi as f64) * TWO_128 + (lo as f64);
        match self {
            DataType::Decimal { scale, .. } => {
                let scale_f = POW10
                    .get(usize::from(scale))
                    .map_or_else(|| 10f64.powi(i32::from(scale)), |p| p.unsigned_abs() as f64);
                sum_f / (count as f64 * scale_f)
            }
            _ => sum_f / (count as f64),
        }
    }

    /// Builds an `AVG` result [`crate::batch::Column`] from non-null `(sum, count)` pairs
    /// (`ADR-0026`): returns a harmonized `Decimal(38, col_scale)` column for `Decimal` inputs
    /// and a `Float64` column for `Int64` inputs.
    pub fn avg_finish_column_i128(
        self,
        items: impl IntoIterator<Item = (i128, u64)>,
    ) -> Result<crate::batch::Column> {
        match self {
            DataType::Decimal { precision, scale } => {
                let out = avg_scale(precision, scale);
                let mut col = crate::batch::Column::with_capacity(
                    DataType::Decimal {
                        precision: MAX_DECIMAL_PRECISION,
                        scale: out,
                    },
                    0,
                );
                for (sum, count) in items {
                    let hi = if sum < 0 { -1 } else { 0 };
                    let d = Decimal::div_i192_by_u64(sum.cast_unsigned(), hi, scale, count, out)?;
                    col.push(&Value::Decimal(d));
                }
                Ok(col)
            }
            _ => {
                let vals: Vec<F64> = items
                    .into_iter()
                    .map(|(sum, count)| F64::new(self.avg_finish(sum, count)))
                    .collect();
                let validity = vec![true; vals.len()];
                Ok(crate::batch::Column::typed(
                    DataType::Float64,
                    crate::batch::ColumnVec::Float64(vals),
                    validity,
                ))
            }
        }
    }

    /// Builds an `AVG` result [`crate::batch::Column`] from `(lo, hi, count, is_valid)` 192-bit
    /// sums (`ADR-0026`): returns a harmonized `Decimal(38, col_scale)` column for `Decimal`
    /// inputs and a `Float64` column for `Int64` inputs.
    pub fn avg_finish_column_i192(
        self,
        items: impl IntoIterator<Item = (u128, i64, u64, bool)>,
    ) -> Result<crate::batch::Column> {
        match self {
            DataType::Decimal { precision, scale } => {
                let out = avg_scale(precision, scale);
                let mut col = crate::batch::Column::with_capacity(
                    DataType::Decimal {
                        precision: MAX_DECIMAL_PRECISION,
                        scale: out,
                    },
                    0,
                );
                for (lo, hi, count, valid) in items {
                    if valid {
                        let d = Decimal::div_i192_by_u64(lo, hi, scale, count, out)?;
                        col.push(&Value::Decimal(d));
                    } else {
                        col.push_null();
                    }
                }
                Ok(col)
            }
            _ => {
                let mut vals = Vec::new();
                let mut validity = Vec::new();
                for (lo, hi, count, valid) in items {
                    if valid {
                        vals.push(F64::new(self.avg_finish_i192(lo, hi, count)));
                        validity.push(true);
                    } else {
                        vals.push(F64::new(0.0));
                        validity.push(false);
                    }
                }
                Ok(crate::batch::Column::typed(
                    DataType::Float64,
                    crate::batch::ColumnVec::Float64(vals),
                    validity,
                ))
            }
        }
    }

    /// Parses `text` as a value of this type: `Int64` and `Float64` as Rust parses them,
    /// `true`/`false`, text as is, JSON normalized, decimals as [`Decimal::parse`] at the
    /// type's scale and within its precision (`"12.50"`), dates `YYYY-MM-DD`, timestamps
    /// `YYYY-MM-DDTHH:MM:SS[.ffffff]`.
    ///
    /// # Errors
    ///
    /// `InvalidValue` (`InvalidJson` for JSON) for text that is not a value of the type.
    pub fn parse_value(self, text: &str) -> Result<Value> {
        let bad = || invalid_value(format!("{text:?} is not a {self:?}"));
        Ok(match self {
            DataType::Int16 => Value::Int16(text.parse().map_err(|_| bad())?),
            DataType::Int32 => Value::Int32(text.parse().map_err(|_| bad())?),
            DataType::Int64 => Value::Int64(text.parse().map_err(|_| bad())?),
            DataType::Float32 => Value::float32(Self::parse_pg_float32(text)?),
            DataType::Float64 => Value::float(Self::parse_pg_float(text)?),
            DataType::Bool => match text {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => return Err(bad()),
            },
            DataType::Text => Value::text(text),
            DataType::Json => Value::Json(Json::parse(text)?),
            DataType::Decimal { scale, .. } => {
                let v = Value::Decimal(Decimal::parse(text, scale)?);
                if !self.admits(&v) {
                    return Err(bad());
                }
                v
            }
            DataType::Date => Value::Date(Date::parse(text)?),
            DataType::Timestamp => Value::Timestamp(TimestampMicros::parse(text)?),
            DataType::Timestamptz => Value::Timestamptz(TimestampMicros::parse_pg_tz(text)?),
            DataType::Uuid => Value::Uuid(parse_uuid_bytes(text)?),
            DataType::Bytes => {
                let hex = text
                    .strip_prefix("\\x")
                    .or_else(|| text.strip_prefix("0x"))
                    .unwrap_or(text);
                if !hex.len().is_multiple_of(2) {
                    return Err(bad());
                }
                let mut out = Vec::with_capacity(hex.len() / 2);
                for pair in hex.as_bytes().as_chunks::<2>().0 {
                    let hi = hex_nibble(pair[0]).ok_or_else(bad)?;
                    let lo = hex_nibble(pair[1]).ok_or_else(bad)?;
                    out.push((hi << 4) | lo);
                }
                Value::bytes(out)
            }
            DataType::Array(elem) => {
                Value::Array(crate::array_val::ArrayVal::parse_pg_text(elem, text)?)
            }
        })
    }

    /// Parses a PostgreSQL boolean text literal (`parse_bool_with_len`: trimmed, case-insensitive
    /// prefix of `true`/`yes`/`on`/`1` or `false`/`no`/`off`/`0`, with `o` rejected as ambiguous).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidValue`] (`SQLSTATE 22P02`) on invalid boolean text.
    pub fn parse_pg_bool(text: &str) -> Result<bool> {
        let s = text.trim();
        let bytes = s.as_bytes();
        let len = bytes.len();
        if len == 0 {
            return Err(invalid_value(format!(
                "invalid input syntax for type boolean: {text:?}"
            )));
        }
        let prefix_eq =
            |target: &str| len <= target.len() && s.eq_ignore_ascii_case(&target[..len]);
        let parsed = match bytes[0] {
            b't' | b'T' if prefix_eq("true") => Some(true),
            b'f' | b'F' if prefix_eq("false") => Some(false),
            b'y' | b'Y' if prefix_eq("yes") => Some(true),
            b'n' | b'N' if prefix_eq("no") => Some(false),
            b'o' | b'O' if len >= 2 && s.eq_ignore_ascii_case("on") => Some(true),
            b'o' | b'O' if len >= 2 && prefix_eq("off") => Some(false),
            b'1' if len == 1 => Some(true),
            b'0' if len == 1 => Some(false),
            _ => None,
        };
        parsed.ok_or_else(|| {
            invalid_value(format!("invalid input syntax for type boolean: {text:?}"))
        })
    }

    /// Parses a PostgreSQL `bytea` text literal (`byteain`): `\x<hex>` hex format or escape format
    /// (`\\`, `\OOO` octal, and raw bytes). Rejects odd-length hex or invalid hex digits with
    /// [`Error::InvalidParameterValue`] (`SQLSTATE 22023`, matching PostgreSQL `hex_decode_safe`)
    /// and invalid backslash escapes with [`Error::InvalidValue`] (`SQLSTATE 22P02`).
    pub fn parse_pg_bytea(text: &str) -> Result<Value> {
        let bad = || invalid_value(format!("invalid input syntax for type bytea: {text:?}"));
        if let Some(hex) = text.strip_prefix("\\x") {
            let bad_hex = || Error::InvalidParameterValue {
                message: format!("invalid input syntax for type bytea: {text:?}"),
            };
            if !hex.len().is_multiple_of(2) {
                return Err(bad_hex());
            }
            let mut out = Vec::with_capacity(hex.len() / 2);
            for pair in hex.as_bytes().as_chunks::<2>().0 {
                let hi = hex_nibble(pair[0]).ok_or_else(bad_hex)?;
                let lo = hex_nibble(pair[1]).ok_or_else(bad_hex)?;
                out.push((hi << 4) | lo);
            }
            return Ok(Value::bytes(out));
        }
        let bytes = text.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                if i + 1 >= bytes.len() {
                    return Err(bad());
                }
                if bytes[i + 1] == b'\\' {
                    out.push(b'\\');
                    i += 2;
                } else if i + 3 < bytes.len()
                    && (b'0'..=b'3').contains(&bytes[i + 1])
                    && (b'0'..=b'7').contains(&bytes[i + 2])
                    && (b'0'..=b'7').contains(&bytes[i + 3])
                {
                    let val = ((bytes[i + 1] - b'0') << 6)
                        | ((bytes[i + 2] - b'0') << 3)
                        | (bytes[i + 3] - b'0');
                    out.push(val);
                    i += 4;
                } else {
                    return Err(bad());
                }
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        Ok(Value::bytes(out))
    }

    /// Parses a PostgreSQL integer text literal (`int8in`): trimmed, optional sign, decimal or
    /// `0x`/`0o`/`0b` radix prefix, distinguishing overflow (`NumericOverflow` / `22003`) from
    /// syntax errors (`InvalidValue` / `22P02`).
    pub fn parse_pg_int(text: &str) -> Result<i64> {
        let s = text.trim();
        let (neg, rest) = match s.as_bytes().first() {
            Some(b'-') => (true, &s[1..]),
            Some(b'+') => (false, &s[1..]),
            _ => (false, s),
        };
        let radix_pair = rest
            .strip_prefix("0x")
            .or_else(|| rest.strip_prefix("0X"))
            .map(|d| (16u32, d))
            .or_else(|| {
                rest.strip_prefix("0o")
                    .or_else(|| rest.strip_prefix("0O"))
                    .map(|d| (8u32, d))
            })
            .or_else(|| {
                rest.strip_prefix("0b")
                    .or_else(|| rest.strip_prefix("0B"))
                    .map(|d| (2u32, d))
            });
        if let Some((radix, digits)) = radix_pair {
            if digits.is_empty() || digits.starts_with(['+', '-']) {
                return Err(invalid_value(format!("invalid integer in CAST: {text:?}")));
            }
            let mag = u64::from_str_radix(digits, radix).map_err(|e| {
                if matches!(e.kind(), std::num::IntErrorKind::PosOverflow) {
                    Error::NumericOverflow
                } else {
                    invalid_value(format!("invalid integer in CAST: {text:?}"))
                }
            })?;
            if neg {
                if mag == (i64::MIN as u64) {
                    return Ok(i64::MIN);
                }
                let signed = i64::try_from(mag).map_err(|_| Error::NumericOverflow)?;
                return Ok(-signed);
            }
            return i64::try_from(mag).map_err(|_| Error::NumericOverflow);
        }
        s.parse::<i64>().map_err(|e| {
            if matches!(
                e.kind(),
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow
            ) {
                Error::NumericOverflow
            } else {
                invalid_value(format!("invalid integer in CAST: {text:?}"))
            }
        })
    }

    /// Parses a PostgreSQL `float4` text literal (`float4in`).
    pub fn parse_pg_float32(text: &str) -> Result<f32> {
        let s = text.trim();
        let f = s
            .parse::<f32>()
            .map_err(|_| invalid_value(format!("invalid input syntax for type real: {text:?}")))?;
        if f.is_infinite() {
            let bare = s.strip_prefix(['+', '-']).unwrap_or(s);
            if !bare.eq_ignore_ascii_case("infinity") && !bare.eq_ignore_ascii_case("inf") {
                return Err(Error::NumericOverflow);
            }
        }
        Ok(f)
    }

    /// Parses a PostgreSQL `float8` text literal (`float8in`): trimmed decimal/scientific float
    /// plus `NaN`, `Infinity`, `-Infinity`, `+Infinity`, `inf`, `-inf`, `+inf` (case-insensitive).
    pub fn parse_pg_float(text: &str) -> Result<f64> {
        let s = text.trim();
        let f = s.parse::<f64>().map_err(|_| {
            invalid_value(format!(
                "invalid input syntax for type double precision: {text:?}"
            ))
        })?;
        // Reject finite decimal overflow to infinity (e.g. "1e400") while allowing explicit
        // `Infinity`/`-Infinity`/`NaN` text literals (PostgreSQL `float8in` semantics).
        if f.is_infinite() {
            let bare = s.strip_prefix(['+', '-']).unwrap_or(s);
            if !bare.eq_ignore_ascii_case("infinity") && !bare.eq_ignore_ascii_case("inf") {
                return Err(Error::NumericOverflow);
            }
        }
        Ok(f)
    }

    /// Parses `text` as a SQL assignment/cast value of this type: for `Decimal(p, s)`, rounds
    /// excess fractional digits half away from zero per SQL / PostgreSQL (`ADR-0026`) and
    /// rejects integer overflow with [`Error::NumericOverflow`]; for `Bool`, accepts PostgreSQL
    /// boolean text literals via [`Self::parse_pg_bool`]; for `Bytes`, parses PostgreSQL `bytea`
    /// hex/escape syntax via [`Self::parse_pg_bytea`]; for integer and float types, accepts
    /// trimmed PG literals including `NaN`/`Infinity`/`-Infinity` and range-checks `Int16`/`Int32`;
    /// delegates to [`Self::parse_value`] for all other types.
    pub fn parse_assignment_value(self, text: &str) -> Result<Value> {
        match self {
            DataType::Int16 => Self::parse_pg_int(text).and_then(|n| {
                i16::try_from(n)
                    .map(Value::Int16)
                    .map_err(|_| Error::NumericOverflow)
            }),
            DataType::Int32 => Self::parse_pg_int(text).and_then(|n| {
                i32::try_from(n)
                    .map(Value::Int32)
                    .map_err(|_| Error::NumericOverflow)
            }),
            DataType::Int64 => Self::parse_pg_int(text).map(Value::Int64),
            DataType::Float32 => Self::parse_pg_float32(text).map(Value::float32),
            DataType::Float64 => Self::parse_pg_float(text).map(Value::float),
            DataType::Decimal { precision, scale } => {
                Decimal::parse_rounded(text, precision, scale).map(Value::Decimal)
            }
            DataType::Bool => Self::parse_pg_bool(text).map(Value::Bool),
            DataType::Bytes => Self::parse_pg_bytea(text),
            DataType::Timestamp => TimestampMicros::parse_pg(text).map(Value::Timestamp),
            DataType::Timestamptz => TimestampMicros::parse_pg_tz(text).map(Value::Timestamptz),
            DataType::Uuid => parse_uuid_bytes(text).map(Value::Uuid),
            _ => self.parse_value(text),
        }
    }

    /// Parses an untyped SQL string literal (`'...'`, PostgreSQL `unknown`) being compared with a
    /// typed operand of this type (`ADR-0058`, `ADR-0062`).
    ///
    /// Unlike [`Self::parse_assignment_value`], `Decimal` preserves the literal's exact natural
    /// scale via [`Decimal::parse_untyped`] so `numeric(10, 2) = '1.234'` evaluates `false` rather
    /// than rounding `'1.234'` to `1.23`. All other types validate syntax (`22P02`) and range
    /// (`22003`) strictly against `self`.
    pub fn parse_untyped_cmp_literal(self, text: &str) -> Result<Value> {
        match self {
            DataType::Text => Ok(Value::text(text)),
            DataType::Decimal { .. } => Decimal::parse_untyped(text.trim()).map(Value::Decimal),
            other => other.parse_assignment_value(text),
        }
    }

    /// Parses one PostgreSQL array element string according to `self`, preserving full natural
    /// precision and scale for `NUMERIC[]` elements instead of rounding to `Decimal(38, 6)`
    /// (`ADR-0026`).
    pub fn parse_array_element(self, text: &str) -> Result<Value> {
        match self {
            DataType::Decimal { .. } => Decimal::parse_untyped(text.trim()).map(Value::Decimal),
            other => other.parse_assignment_value(text),
        }
    }

    /// Parses a SQL text literal for comparison against a value of this type (e.g. `= ANY(array)`),
    /// preserving full untyped decimal scale for numeric comparisons and falling back to
    /// `Decimal` / `Float64` when an integer or `Decimal` LHS meets a wider numeric element
    /// (`ADR-0026`).
    pub fn parse_comparison_value(self, text: &str) -> Result<Value> {
        let trimmed = text.trim();
        match self {
            DataType::Decimal { .. } => Decimal::parse_untyped(trimmed)
                .map(Value::Decimal)
                .or_else(|e| {
                    DataType::Float64
                        .parse_assignment_value(trimmed)
                        .map_err(|_| e)
                }),
            DataType::Int16 | DataType::Int32 | DataType::Int64 => {
                self.parse_assignment_value(text).or_else(|e| {
                    Decimal::parse_untyped(trimmed)
                        .map(Value::Decimal)
                        .or_else(|_| DataType::Float64.parse_assignment_value(trimmed))
                        .map_err(|_| e)
                })
            }
            other => other.parse_assignment_value(text),
        }
    }

    /// Parses a SQL fixed-point decimal literal (e.g. `12345678901234.5678`) directly into this
    /// type when it is a `DECIMAL` type, rounding excess fractional digits half away from zero
    /// (`ADR-0026`), and returning `Ok(None)` for non-decimal types.
    pub fn parse_decimal_literal(self, text: &str) -> Result<Option<Value>> {
        match self {
            DataType::Decimal { precision, scale } => {
                Decimal::parse_rounded(text, precision, scale)
                    .map(Value::Decimal)
                    .map(Some)
            }
            _ => Ok(None),
        }
    }

    /// Resolves a non-parameterized SQL type name (ASCII case-insensitive) to its [`DataType`].
    pub fn from_sql_name(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "SMALLINT" | "INT2" | "SMALLSERIAL" => Some(Self::Int16),
            "INT" | "INTEGER" | "INT4" | "SERIAL" => Some(Self::Int32),
            "BIGINT" | "INT64" | "INT8" | "OID" | "BIGSERIAL" => Some(Self::Int64),
            "REAL" | "FLOAT4" => Some(Self::Float32),
            "FLOAT" | "DOUBLE" | "FLOAT64" | "FLOAT8" => Some(Self::Float64),
            "BOOL" | "BOOLEAN" => Some(Self::Bool),
            "TEXT" | "VARCHAR" | "STRING" | "CHAR" | "BPCHAR" | "CHARACTER" | "NAME"
            | "REGCLASS" | "REGTYPE" | "REGNAMESPACE" | "REGPROC" | "REGPROCEDURE" | "REGOPER"
            | "REGOPERATOR" | "REGROLE" | "REGCONFIG" | "REGDICTIONARY" => Some(Self::Text),
            "UUID" => Some(Self::Uuid),
            "JSON" | "JSONB" => Some(Self::Json),
            "DATE" => Some(Self::Date),
            "TIMESTAMP" => Some(Self::Timestamp),
            "TIMESTAMPTZ" => Some(Self::Timestamptz),
            "BYTES" | "BLOB" | "BYTEA" | "BINARY" | "VARBINARY" => Some(Self::Bytes),
            _ => None,
        }
    }

    /// Standard PostgreSQL wire protocol type OID for this [`DataType`].
    pub fn pg_oid(self) -> i32 {
        match self {
            Self::Bool => 16,             // BOOLOID
            Self::Bytes => 17,            // BYTEAOID
            Self::Int64 => 20,            // INT8OID
            Self::Int16 => 21,            // INT2OID
            Self::Int32 => 23,            // INT4OID
            Self::Text => 25,             // TEXTOID
            Self::Json => 114,            // JSONOID
            Self::Float32 => 700,         // FLOAT4OID
            Self::Float64 => 701,         // FLOAT8OID
            Self::Date => 1082,           // DATEOID
            Self::Timestamp => 1114,      // TIMESTAMPOID
            Self::Timestamptz => 1184,    // TIMESTAMPTZOID
            Self::Decimal { .. } => 1700, // NUMERICOID
            Self::Uuid => 2950,           // UUIDOID
            Self::Array(elem) => match elem {
                ArrayElemType::Bool => 1000,           // _bool
                ArrayElemType::Bytes => 1001,          // _bytea
                ArrayElemType::Int16 => 1005,          // _int2
                ArrayElemType::Int32 => 1007,          // _int4
                ArrayElemType::Text => 1009,           // _text
                ArrayElemType::Int64 => 1016,          // _int8
                ArrayElemType::Float32 => 1021,        // _float4
                ArrayElemType::Float64 => 1022,        // _float8
                ArrayElemType::Timestamp => 1115,      // _timestamp
                ArrayElemType::Date => 1182,           // _date
                ArrayElemType::Timestamptz => 1185,    // _timestamptz
                ArrayElemType::Decimal { .. } => 1231, // _numeric
                ArrayElemType::Uuid => 2951,           // _uuid
                ArrayElemType::Json => 199,            // _json
            },
        }
    }

    /// Maps a PostgreSQL wire type OID to a RizzDB [`DataType`], if supported.
    pub fn from_pg_oid(oid: i32) -> Option<Self> {
        match oid {
            16 => Some(Self::Bool),
            17 => Some(Self::Bytes),
            20 | 26 => Some(Self::Int64),
            21 => Some(Self::Int16),
            22 => Some(Self::Array(ArrayElemType::Int16)), // int2vector
            23 => Some(Self::Int32),
            19 | 25 | 1042 | 1043 | 2205 | 2206 => Some(Self::Text),
            30 => Some(Self::Array(ArrayElemType::Int64)), // oidvector
            114 | 3802 => Some(Self::Json),
            199 | 3807 => Some(Self::Array(ArrayElemType::Json)),
            700 => Some(Self::Float32),
            701 => Some(Self::Float64),
            1000 => Some(Self::Array(ArrayElemType::Bool)),
            1001 => Some(Self::Array(ArrayElemType::Bytes)),
            1005 => Some(Self::Array(ArrayElemType::Int16)),
            1007 => Some(Self::Array(ArrayElemType::Int32)),
            1009 | 1014 | 1015 | 1003 => Some(Self::Array(ArrayElemType::Text)),
            1016 | 1028 => Some(Self::Array(ArrayElemType::Int64)),
            1021 => Some(Self::Array(ArrayElemType::Float32)),
            1022 => Some(Self::Array(ArrayElemType::Float64)),
            1082 => Some(Self::Date),
            1114 => Some(Self::Timestamp),
            1115 => Some(Self::Array(ArrayElemType::Timestamp)),
            1182 => Some(Self::Array(ArrayElemType::Date)),
            1184 => Some(Self::Timestamptz),
            1185 => Some(Self::Array(ArrayElemType::Timestamptz)),
            1231 => Some(Self::Array(ArrayElemType::Decimal {
                precision: MAX_DECIMAL_PRECISION,
                scale: 6,
            })),
            1700 => Some(Self::Decimal {
                precision: MAX_DECIMAL_PRECISION,
                scale: 6,
            }),
            2950 => Some(Self::Uuid),
            2951 => Some(Self::Array(ArrayElemType::Uuid)),
            _ => None,
        }
    }

    /// Validates that a binary array header's element OID is a supported scalar (non-array) type
    /// matching `expected` when provided, returning the resolved element [`DataType`].
    ///
    /// Rejects nested array element OIDs (preventing unbounded recursion between
    /// `decode_pg_binary_array` and `decode_pg_binary_oid`) as well as element OIDs incompatible
    /// with the declared target array type.
    pub fn resolve_pg_binary_array_elem(
        wire_elem_oid: i32,
        expected: Option<Self>,
    ) -> Result<Self> {
        let wire_dt = Self::from_pg_oid(wire_elem_oid).ok_or_else(|| {
            invalid_value(format!(
                "unsupported binary array element OID {wire_elem_oid}"
            ))
        })?;
        if matches!(wire_dt, Self::Array(_)) {
            return Err(invalid_value(format!(
                "nested binary array element OID {wire_elem_oid} is not supported"
            )));
        }
        if let Some(exp) = expected {
            let compatible = matches!((exp, wire_dt), (Self::Decimal { .. }, Self::Decimal { .. }))
                || exp == wire_dt;
            if !compatible {
                return Err(invalid_value(format!(
                    "binary array element OID {wire_elem_oid} ({wire_dt:?}) does not match expected {exp:?}"
                )));
            }
        }
        Ok(expected.unwrap_or(wire_dt))
    }

    /// PostgreSQL `pg_type.typname` (`udt_name` in `information_schema.columns`, ADR-0057).
    pub fn pg_type_name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Bytes => "bytea",
            Self::Int16 => "int2",
            Self::Int32 => "int4",
            Self::Int64 => "int8",
            Self::Text => "text",
            Self::Json => "json",
            Self::Float32 => "float4",
            Self::Float64 => "float8",
            Self::Date => "date",
            Self::Timestamp => "timestamp",
            Self::Timestamptz => "timestamptz",
            Self::Uuid => "uuid",
            Self::Decimal { .. } => "numeric",
            Self::Array(_) => self.pg_short_name(),
        }
    }

    /// PostgreSQL `information_schema.columns.data_type` display spelling (ADR-0057).
    pub fn pg_info_schema_type(self) -> &'static str {
        match self {
            Self::Bool => "boolean",
            Self::Bytes => "bytea",
            Self::Int16 => "smallint",
            Self::Int32 => "integer",
            Self::Int64 => "bigint",
            Self::Text => "text",
            Self::Json => "json",
            Self::Float32 => "real",
            Self::Float64 => "double precision",
            Self::Date => "date",
            Self::Timestamp => "timestamp without time zone",
            Self::Timestamptz => "timestamp with time zone",
            Self::Uuid => "uuid",
            Self::Decimal { .. } => "numeric",
            Self::Array(_) => "ARRAY",
        }
    }

    /// PostgreSQL `pg_attribute.atttypmod` (`-1` when unparameterized; `(precision << 16 | scale) + 4`
    /// for `Decimal`, matching PostgreSQL's `VARHDRSZ = 4` convention, ADR-0057).
    pub fn pg_typmod(self) -> i32 {
        match self {
            Self::Decimal { precision, scale } => {
                ((i32::from(precision) << 16) | i32::from(scale)) + 4
            }
            _ => -1,
        }
    }

    /// `(numeric_precision, numeric_scale)` for `information_schema.columns` (ADR-0057).
    pub fn pg_numeric_precision_scale(self) -> (Option<i64>, Option<i64>) {
        match self {
            Self::Int16 => (Some(16), Some(0)),
            Self::Int32 => (Some(32), Some(0)),
            Self::Int64 => (Some(64), Some(0)),
            Self::Float32 => (Some(24), None),
            Self::Float64 => (Some(53), None),
            Self::Decimal { precision, scale } => {
                (Some(i64::from(precision)), Some(i64::from(scale)))
            }
            _ => (None, None),
        }
    }

    /// PostgreSQL `pg_attribute.attbyval` flag.
    pub fn pg_byval(self) -> bool {
        matches!(
            self,
            Self::Bool
                | Self::Int16
                | Self::Int32
                | Self::Int64
                | Self::Float32
                | Self::Float64
                | Self::Date
                | Self::Timestamp
                | Self::Timestamptz
        )
    }

    /// PostgreSQL `pg_attribute.attstorage` code (`'p'` plain, `'x'` extended, `'m'` main).
    pub fn pg_storage_code(self) -> &'static str {
        match self {
            Self::Bool
            | Self::Int16
            | Self::Int32
            | Self::Int64
            | Self::Float32
            | Self::Float64
            | Self::Date
            | Self::Timestamp
            | Self::Timestamptz
            | Self::Uuid => "p",
            Self::Decimal { .. } => "m",
            Self::Text | Self::Json | Self::Bytes | Self::Array(_) => "x",
        }
    }

    /// PostgreSQL `pg_attribute.attalign` code (`'c'` char, `'s'` short, `'i'` int, `'d'` double).
    pub fn pg_align_code(self) -> &'static str {
        match self {
            Self::Bool | Self::Uuid => "c",
            Self::Int16 => "s",
            Self::Int32
            | Self::Float32
            | Self::Date
            | Self::Text
            | Self::Json
            | Self::Bytes
            | Self::Array(_)
            | Self::Decimal { .. } => "i",
            Self::Int64 | Self::Float64 | Self::Timestamp | Self::Timestamptz => "d",
        }
    }

    /// Implements PostgreSQL `pg_catalog.format_type(typid, typmod)` for built-in OIDs (ADR-0057).
    pub fn format_pg_type_oid(oid: i64, typmod: i64) -> String {
        match oid {
            16 => "boolean".to_owned(),
            17 => "bytea".to_owned(),
            19 => "name".to_owned(),
            20 => "bigint".to_owned(),
            21 => "smallint".to_owned(),
            22 => "int2vector".to_owned(),
            23 => "integer".to_owned(),
            25 => "text".to_owned(),
            26 => "oid".to_owned(),
            30 => "oidvector".to_owned(),
            114 => "json".to_owned(),
            199 => "json[]".to_owned(),
            700 => "real".to_owned(),
            701 => "double precision".to_owned(),
            1000 => "boolean[]".to_owned(),
            1001 => "bytea[]".to_owned(),
            1005 => "smallint[]".to_owned(),
            1007 => "integer[]".to_owned(),
            1009 => "text[]".to_owned(),
            1014 => "character[]".to_owned(),
            1015 => "character varying[]".to_owned(),
            1016 => "bigint[]".to_owned(),
            1021 => "real[]".to_owned(),
            1022 => "double precision[]".to_owned(),
            1028 => "oid[]".to_owned(),
            1042 => {
                if typmod >= 4 {
                    format!("character({})", typmod - 4)
                } else {
                    "character".to_owned()
                }
            }
            1043 => {
                if typmod >= 4 {
                    format!("character varying({})", typmod - 4)
                } else {
                    "character varying".to_owned()
                }
            }
            1082 => "date".to_owned(),
            1114 => "timestamp without time zone".to_owned(),
            1115 => "timestamp without time zone[]".to_owned(),
            1182 => "date[]".to_owned(),
            1184 => "timestamp with time zone".to_owned(),
            1185 => "timestamp with time zone[]".to_owned(),
            1231 => "numeric[]".to_owned(),
            1700 => {
                if typmod >= 4 {
                    let raw = typmod - 4;
                    let prec = (raw >> 16) & 0xFFFF;
                    let scale = raw & 0xFFFF;
                    format!("numeric({prec},{scale})")
                } else {
                    "numeric".to_owned()
                }
            }
            2205 => "regclass".to_owned(),
            2206 => "regtype".to_owned(),
            2950 => "uuid".to_owned(),
            2951 => "uuid[]".to_owned(),
            3802 => "jsonb".to_owned(),
            other => format!("oid({other})"),
        }
    }

    /// Decodes a PostgreSQL v3 text parameter cell from an explicit wire type `oid` when the
    /// SQL statement did not constrain the parameter's exact [`DataType`]. Preserves the literal's
    /// fractional scale for `NUMERICOID` (1700). Returns `None` if `oid` is `0` or unrecognized.
    pub fn decode_pg_text_oid(oid: i32, text: &str) -> Option<Result<Value>> {
        if oid == 1700 {
            return Some(Decimal::parse_untyped(text).map(Value::Decimal));
        }
        if oid == 17 {
            return Some(Self::parse_pg_bytea(text));
        }
        if oid == 22 {
            return Some(crate::array::parse_pg_int2vector(text).map(Value::Array));
        }
        if oid == 30 {
            return Some(crate::array::parse_pg_oidvector(text).map(Value::Array));
        }
        Self::from_pg_oid(oid).map(|dt| dt.parse_value(text))
    }

    /// Parses a PostgreSQL text-format bound parameter against an inferred column type.
    /// For `Decimal` columns, preserves the parameter's exact natural scale via
    /// [`Decimal::parse_untyped`] so `SELECT $1` does not pad to a synthetic scale, `WHERE`
    /// predicates remain lossless, and `INSERT`/`UPDATE` coerce to target `(precision, scale)`
    /// (`ADR-0026`).
    pub fn parse_pg_text_param(self, text: &str) -> Result<Value> {
        match self {
            DataType::Decimal { .. } => Decimal::parse_untyped(text).map(Value::Decimal),
            DataType::Bytes => Self::parse_pg_bytea(text),
            _ => self.parse_value(text),
        }
    }

    /// Fixed PostgreSQL `RowDescription` type size (`-1` for variable-length types).
    pub fn pg_type_size(self) -> i16 {
        match self {
            Self::Bool => 1,
            Self::Int16 => 2,
            Self::Int32 | Self::Float32 | Self::Date => 4,
            Self::Int64 | Self::Float64 | Self::Timestamp | Self::Timestamptz => 8,
            Self::Uuid => 16,
            Self::Text | Self::Json | Self::Bytes | Self::Decimal { .. } | Self::Array(_) => -1,
        }
    }

    /// Whether this type supports PostgreSQL v3 binary wire format in `RowDescription` / `DataRow`.
    pub fn pg_supports_binary(self) -> bool {
        true
    }

    /// Writes `val` in PostgreSQL v3 text wire format for this [`DataType`], returning `false`
    /// for `Value::Null`.
    pub fn write_pg_text_value(self, val: &Value, out: &mut Vec<u8>) -> bool {
        if *val == Value::Null {
            return false;
        }
        if let (Self::Timestamptz, Value::Timestamp(ts)) = (self, val) {
            out.extend_from_slice(ts.format_pg_tz().as_bytes());
            return true;
        }
        val.write_pg_text(out)
    }

    /// Writes `val` in PostgreSQL v3 binary wire format for this [`DataType`], returning
    /// `Ok(false)` for `Value::Null`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidValue`] if a structured array cell cannot be encoded in binary wire
    /// format (never falls back to raw UTF-8 text inside a binary `DataRow` cell).
    pub fn write_pg_binary_value(self, val: &Value, out: &mut Vec<u8>) -> Result<bool> {
        if *val == Value::Null {
            return Ok(false);
        }
        if let Self::Array(elem) = self {
            let Value::Array(arr) = val else {
                return Err(invalid_value(format!(
                    "expected binary ArrayVal for {self:?}, found {val:?}"
                )));
            };
            let start = out.len();
            if let Err(e) = arr.encode_pg_binary(elem.to_data_type(), out) {
                out.truncate(start);
                return Err(e);
            }
            return Ok(true);
        }
        Ok(val.write_pg_binary(out))
    }

    /// Decodes a PostgreSQL v3 binary parameter cell when the client declared `oid` explicitly.
    /// Returns `None` if `oid` is `0` (unspecified) or unrecognized.
    pub fn decode_pg_binary_oid(oid: i32, bytes: &[u8]) -> Option<Result<Value>> {
        const PG_EPOCH_DAYS_OFFSET: i32 = 10_957;
        const PG_EPOCH_MICROS_OFFSET: i64 = 946_684_800_000_000;

        if let Some(Self::Array(elem)) = Self::from_pg_oid(oid) {
            return Some(
                crate::array::decode_pg_binary_array_val(bytes, Some(elem.to_data_type()))
                    .map(Value::Array),
            );
        }

        Some(match oid {
            16 => {
                if bytes.len() != 1 {
                    Err(invalid_value("binary BOOL expects 1 byte"))
                } else {
                    Ok(Value::Bool(bytes[0] != 0))
                }
            }
            21 => bytes
                .try_into()
                .map(|arr: [u8; 2]| Value::Int16(i16::from_be_bytes(arr)))
                .map_err(|_| invalid_value("binary INT2 expects 2 bytes")),
            23 => bytes
                .try_into()
                .map(|arr: [u8; 4]| Value::Int32(i32::from_be_bytes(arr)))
                .map_err(|_| invalid_value("binary INT4 expects 4 bytes")),
            20 => bytes
                .try_into()
                .map(|arr: [u8; 8]| Value::Int64(i64::from_be_bytes(arr)))
                .map_err(|_| invalid_value("binary INT8 expects 8 bytes")),
            700 => bytes
                .try_into()
                .map(|arr: [u8; 4]| Value::float32(f32::from_be_bytes(arr)))
                .map_err(|_| invalid_value("binary FLOAT4 expects 4 bytes")),
            701 => bytes
                .try_into()
                .map(|arr: [u8; 8]| Value::float(f64::from_be_bytes(arr)))
                .map_err(|_| invalid_value("binary FLOAT8 expects 8 bytes")),
            1700 => Decimal::decode_pg_binary(bytes).map(Value::Decimal),
            17 => Ok(Value::bytes(bytes.to_vec())),
            19 | 25 | 705 | 1042 | 1043 => {
                decode_utf8_no_nul(bytes, "binary text").map(Value::text)
            }
            114 => decode_utf8_no_nul(bytes, "binary json").and_then(|s| Self::Json.parse_value(s)),
            3802 => {
                let payload = bytes.strip_prefix(&[1]).unwrap_or(bytes);
                decode_utf8_no_nul(payload, "binary jsonb").and_then(|s| Self::Json.parse_value(s))
            }
            1082 => bytes
                .try_into()
                .map_err(|_| invalid_value("binary DATE expects 4 bytes"))
                .and_then(|arr: [u8; 4]| {
                    Value::date_days(i32::from_be_bytes(arr).saturating_add(PG_EPOCH_DAYS_OFFSET))
                }),
            1114 => bytes
                .try_into()
                .map_err(|_| invalid_value("binary TIMESTAMP expects 8 bytes"))
                .and_then(|arr: [u8; 8]| {
                    Value::timestamp_micros(
                        i64::from_be_bytes(arr).saturating_add(PG_EPOCH_MICROS_OFFSET),
                    )
                }),
            1184 => bytes
                .try_into()
                .map_err(|_| invalid_value("binary TIMESTAMPTZ expects 8 bytes"))
                .and_then(|arr: [u8; 8]| {
                    Value::timestamptz_micros(
                        i64::from_be_bytes(arr).saturating_add(PG_EPOCH_MICROS_OFFSET),
                    )
                }),
            2950 => bytes
                .try_into()
                .map(Value::Uuid)
                .map_err(|_| invalid_value("binary UUID expects 16 bytes")),
            _ => return None,
        })
    }

    /// Decodes a PostgreSQL v3 binary parameter cell according to this [`DataType`].
    pub fn decode_pg_binary(self, bytes: &[u8]) -> Result<Value> {
        const PG_EPOCH_DAYS_OFFSET: i32 = 10_957;
        const PG_EPOCH_MICROS_OFFSET: i64 = 946_684_800_000_000;

        match self {
            Self::Bool if bytes.len() == 1 => Ok(Value::Bool(bytes[0] != 0)),
            Self::Int16 if bytes.len() == 2 => {
                let arr: [u8; 2] = bytes.try_into().expect("2 bytes");
                Ok(Value::Int16(i16::from_be_bytes(arr)))
            }
            Self::Int32 if bytes.len() == 4 => {
                let arr: [u8; 4] = bytes.try_into().expect("4 bytes");
                Ok(Value::Int32(i32::from_be_bytes(arr)))
            }
            Self::Int32 if bytes.len() == 2 => {
                let arr: [u8; 2] = bytes.try_into().expect("2 bytes");
                Ok(Value::Int32(i32::from(i16::from_be_bytes(arr))))
            }
            Self::Int64 if bytes.len() == 8 => {
                let arr: [u8; 8] = bytes.try_into().expect("8 bytes");
                Ok(Value::Int64(i64::from_be_bytes(arr)))
            }
            Self::Int64 if bytes.len() == 4 => {
                let arr: [u8; 4] = bytes.try_into().expect("4 bytes");
                Ok(Value::Int64(i64::from(i32::from_be_bytes(arr))))
            }
            Self::Int64 if bytes.len() == 2 => {
                let arr: [u8; 2] = bytes.try_into().expect("2 bytes");
                Ok(Value::Int64(i64::from(i16::from_be_bytes(arr))))
            }
            Self::Float32 if bytes.len() == 4 => {
                let arr: [u8; 4] = bytes.try_into().expect("4 bytes");
                Ok(Value::float32(f32::from_be_bytes(arr)))
            }
            Self::Float64 if bytes.len() == 8 => {
                let arr: [u8; 8] = bytes.try_into().expect("8 bytes");
                Ok(Value::float(f64::from_be_bytes(arr)))
            }
            Self::Float64 if bytes.len() == 4 => {
                let arr: [u8; 4] = bytes.try_into().expect("4 bytes");
                Ok(Value::float(f64::from(f32::from_be_bytes(arr))))
            }
            Self::Decimal { .. } => Decimal::decode_pg_binary(bytes).map(Value::Decimal),
            Self::Bytes => Ok(Value::bytes(bytes.to_vec())),
            Self::Date if bytes.len() == 4 => {
                let arr: [u8; 4] = bytes.try_into().expect("4 bytes");
                Value::date_days(i32::from_be_bytes(arr).saturating_add(PG_EPOCH_DAYS_OFFSET))
            }
            Self::Timestamp if bytes.len() == 8 => {
                let arr: [u8; 8] = bytes.try_into().expect("8 bytes");
                Value::timestamp_micros(
                    i64::from_be_bytes(arr).saturating_add(PG_EPOCH_MICROS_OFFSET),
                )
            }
            Self::Timestamptz if bytes.len() == 8 => {
                let arr: [u8; 8] = bytes.try_into().expect("8 bytes");
                Value::timestamptz_micros(
                    i64::from_be_bytes(arr).saturating_add(PG_EPOCH_MICROS_OFFSET),
                )
            }
            Self::Uuid if bytes.len() == 16 => {
                let arr: [u8; 16] = bytes.try_into().expect("16 bytes");
                Ok(Value::Uuid(arr))
            }
            Self::Json => {
                let s = decode_utf8_no_nul(bytes, "binary json")?;
                Self::Json.parse_value(s)
            }
            Self::Text => decode_utf8_no_nul(bytes, "binary text").map(Value::text),
            Self::Array(elem) => {
                crate::array::decode_pg_binary_array_val(bytes, Some(elem.to_data_type()))
                    .map(Value::Array)
            }
            other => Err(invalid_value(format!(
                "unsupported binary parameter length {} for {other:?}",
                bytes.len()
            ))),
        }
    }

    /// PostgreSQL 3-tier type-coercion check (`parse_coerce.c`; `ADR-0026`, `ADR-0098`).
    ///
    /// Note that untyped string literals (`unknown`) are parsed at bind time before this check;
    /// `from` here is always a concrete expression [`DataType`].
    #[must_use]
    pub fn can_coerce(from: DataType, to: DataType, ctx: CoercionContext) -> bool {
        if from == to {
            return true;
        }
        match ctx {
            CoercionContext::Implicit => match (from, to) {
                (DataType::Array(a), DataType::Array(b)) => a == b,
                (DataType::Date, DataType::Timestamp | DataType::Timestamptz)
                | (DataType::Timestamp, DataType::Timestamptz)
                | (DataType::Timestamptz, DataType::Timestamp) => true,
                (a, b) if a.is_numeric() && b.is_numeric() => a.common_type(b) == Some(b),
                _ => false,
            },
            CoercionContext::Assignment => match (from, to) {
                (DataType::Array(a), DataType::Array(b)) => Self::can_coerce(
                    a.to_data_type(),
                    b.to_data_type(),
                    CoercionContext::Assignment,
                ),
                (
                    DataType::Int16 | DataType::Int32 | DataType::Int64,
                    DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::Decimal { .. }
                    | DataType::Float32
                    | DataType::Float64,
                )
                | (
                    DataType::Decimal { .. } | DataType::Float32 | DataType::Float64,
                    DataType::Decimal { .. } | DataType::Float32 | DataType::Float64,
                )
                | (DataType::Date, DataType::Timestamp | DataType::Timestamptz)
                | (DataType::Timestamp, DataType::Timestamptz)
                | (DataType::Timestamptz, DataType::Timestamp) => true,
                _ => false,
            },
            CoercionContext::Explicit => match (from, to) {
                (DataType::Uuid, DataType::Text) | (DataType::Text, DataType::Uuid) => true,
                (DataType::Uuid, _) | (_, DataType::Uuid) => false,
                (DataType::Array(_), DataType::Text) | (DataType::Text, DataType::Array(_)) => true,
                (DataType::Array(a), DataType::Array(b)) => Self::can_coerce(
                    a.to_data_type(),
                    b.to_data_type(),
                    CoercionContext::Explicit,
                ),
                (DataType::Array(_), _) | (_, DataType::Array(_)) => false,
                (DataType::Text, _) | (_, DataType::Text) => true,
                (a, b) if a.is_numeric() && b.is_numeric() => true,
                (DataType::Bool, b) if b.is_integer() => true,
                (a, DataType::Bool) if a.is_integer() => true,
                (DataType::Date, DataType::Timestamp | DataType::Timestamptz)
                | (DataType::Timestamp | DataType::Timestamptz, DataType::Date)
                | (DataType::Timestamp, DataType::Timestamptz)
                | (DataType::Timestamptz, DataType::Timestamp) => true,
                (DataType::Json, _) | (_, DataType::Json) => true,
                _ => false,
            },
        }
    }

    /// Checks whether an explicit `CAST(from AS target)` is legal at bind time (`ADR-0098`).
    #[must_use]
    pub fn can_cast_to(from: DataType, target: &crate::semantics::CastTarget) -> bool {
        use crate::semantics::CastTarget;
        match target {
            CastTarget::Scalar {
                data_type: DataType::Text,
                bound: Some(_),
            } if from == DataType::Uuid => false,
            CastTarget::Scalar { data_type, .. } => {
                Self::can_coerce(from, *data_type, CoercionContext::Explicit)
            }
            CastTarget::UnboundedNumeric => {
                from.is_numeric() || matches!(from, DataType::Text | DataType::Json)
            }
            CastTarget::Array(_) => {
                Self::can_coerce(from, target.output_data_type(), CoercionContext::Explicit)
            }
        }
    }

    /// Returns a representative non-null value admitted by `self` (for static DEFAULT checks
    /// against catalog-volatile expressions like `nextval(...)` / `gen_random_uuid()`).
    #[must_use]
    pub fn sample_value(self) -> Value {
        match self {
            DataType::Bool => Value::Bool(false),
            DataType::Int16 => Value::Int16(1),
            DataType::Int32 => Value::Int32(1),
            DataType::Int64 => Value::Int64(1),
            DataType::Float32 => Value::float32(1.0),
            DataType::Float64 => Value::float(1.0),
            DataType::Text => Value::text("a"),
            DataType::Bytes => Value::bytes(Vec::new()),
            DataType::Json => Value::Json(Json::parse("null").expect("valid json")),
            DataType::Decimal { scale, .. } => Value::Decimal(Decimal::from_raw(scale, 0)),
            DataType::Date => Value::Date(Date(0)),
            DataType::Timestamp => Value::Timestamp(TimestampMicros(0)),
            DataType::Timestamptz => Value::Timestamptz(TimestampMicros(0)),
            DataType::Uuid => Value::Uuid([0u8; 16]),
            DataType::Array(elem) => Value::Array(crate::array_val::ArrayVal::empty(elem)),
        }
    }

    /// Whether `v` can be bound directly as a parameter of inferred type `self` without casting
    /// (`ADR-0026`, `ADR-0098`): accepts `NULL`, any value admitted by `self`, and any
    /// `Value::Decimal` for a `Decimal` parameter (preserving natural scale).
    #[inline]
    #[must_use]
    pub fn admits_param(self, v: &Value) -> bool {
        *v == Value::Null
            || self.admits(v)
            || (matches!(self, DataType::Decimal { .. }) && matches!(v, Value::Decimal(_)))
    }

    /// Binds a runtime parameter value against inferred parameter type `self` (`ADR-0026`,
    /// `ADR-0098`).
    ///
    /// For `Decimal` parameters, preserves the caller's exact natural scale (and exact integer
    /// values as scale-0 `Decimal`) so `WHERE` predicates never silently round `10.555` to
    /// `10.56` or overflow narrow column precisions; DML assignment funnels still round and
    /// range-check on write.
    pub fn bind_param_value(self, v: Value) -> Result<Value> {
        if v == Value::Null {
            return Ok(Value::Null);
        }
        if matches!(self, DataType::Decimal { .. }) {
            return v.cast_unbounded_numeric();
        }
        if self.admits(&v) {
            return Ok(v);
        }
        crate::semantics::CastRegistry::cast_scalar(v, self)
    }

    /// Human-readable SQL type name used in `EXPLAIN` output (`ADR-0026`).
    #[must_use]
    pub fn display_sql(self) -> String {
        match self {
            DataType::Int16 => "SMALLINT".to_owned(),
            DataType::Int32 => "INT".to_owned(),
            DataType::Int64 => "BIGINT".to_owned(),
            DataType::Float32 => "REAL".to_owned(),
            DataType::Float64 => "DOUBLE PRECISION".to_owned(),
            DataType::Bool => "BOOL".to_owned(),
            DataType::Text => "TEXT".to_owned(),
            DataType::Json => "JSON".to_owned(),
            DataType::Bytes => "BYTEA".to_owned(),
            DataType::Decimal { precision, scale } => format!("DECIMAL({precision}, {scale})"),
            DataType::Date => "DATE".to_owned(),
            DataType::Timestamp => "TIMESTAMP".to_owned(),
            DataType::Timestamptz => "TIMESTAMPTZ".to_owned(),
            DataType::Uuid => "UUID".to_owned(),
            DataType::Array(elem) => format!("{}[]", elem.to_data_type().display_sql()),
        }
    }

    /// Returns `true` when `CAST(x AS to)` is injective and strictly order-preserving for every
    /// value of `from` (`ADR-0026`, `ADR-0098`), allowing planners to unwrap `CAST(col AS to)`
    /// when pushing index / primary-key / zone-map predicates and lookup joins.
    #[must_use]
    pub const fn is_lossless_order_preserving_cast(from: DataType, to: DataType) -> bool {
        match (from, to) {
            (a, b) if a.eq_const(b) => true,
            (
                DataType::Int16,
                DataType::Int32 | DataType::Int64 | DataType::Float32 | DataType::Float64,
            ) => true,
            (DataType::Int32, DataType::Int64 | DataType::Float64) => true,
            (DataType::Int16, DataType::Decimal { precision, scale }) => {
                precision.saturating_sub(scale) >= 5
            }
            (DataType::Int32, DataType::Decimal { precision, scale }) => {
                precision.saturating_sub(scale) >= 10
            }
            (DataType::Int64, DataType::Decimal { precision, scale }) => {
                precision.saturating_sub(scale) >= 19
            }
            (
                DataType::Decimal {
                    precision: p1,
                    scale: s1,
                },
                DataType::Decimal {
                    precision: p2,
                    scale: s2,
                },
            ) => s2 >= s1 && p2.saturating_sub(s2) >= p1.saturating_sub(s1),
            (DataType::Float32, DataType::Float64) => true,
            (DataType::Date, DataType::Timestamp | DataType::Timestamptz)
            | (DataType::Timestamp, DataType::Timestamptz)
            | (DataType::Timestamptz, DataType::Timestamp) => true,
            _ => false,
        }
    }

    const fn eq_const(self, other: DataType) -> bool {
        match (self, other) {
            (DataType::Int16, DataType::Int16)
            | (DataType::Int32, DataType::Int32)
            | (DataType::Int64, DataType::Int64)
            | (DataType::Float32, DataType::Float32)
            | (DataType::Float64, DataType::Float64)
            | (DataType::Bool, DataType::Bool)
            | (DataType::Text, DataType::Text)
            | (DataType::Json, DataType::Json)
            | (DataType::Bytes, DataType::Bytes)
            | (DataType::Date, DataType::Date)
            | (DataType::Timestamp, DataType::Timestamp)
            | (DataType::Timestamptz, DataType::Timestamptz)
            | (DataType::Uuid, DataType::Uuid) => true,
            (
                DataType::Decimal {
                    precision: p1,
                    scale: s1,
                },
                DataType::Decimal {
                    precision: p2,
                    scale: s2,
                },
            ) => p1 == p2 && s1 == s2,
            _ => false,
        }
    }

    /// Rewrites `col <op> val` (where `col` has type `self`) into an exact or tightened
    /// target-typed comparison for PK/index/zone-map pushdown, folding out-of-range or
    /// fractional comparisons to [`TargetCmp::AlwaysFalse`] / [`TargetCmp::AlwaysTrue`]
    /// (`ADR-0026`, `ADR-0098`).
    #[must_use]
    pub fn coerce_cmp_for_target(self, val: &Value, op: crate::ast::CmpOp) -> TargetCmp {
        use crate::ast::CmpOp;
        if *val == Value::Null {
            return TargetCmp::Unusable;
        }
        if matches!(self, DataType::Float32 | DataType::Float64) {
            return TargetCmp::Unusable;
        }
        if self.admits(val) {
            return TargetCmp::Exact(val.clone());
        }
        let fold_below_min = |op: CmpOp| match op {
            CmpOp::Eq | CmpOp::Lt | CmpOp::Le => TargetCmp::AlwaysFalse,
            CmpOp::Gt | CmpOp::Ge | CmpOp::Ne => TargetCmp::AlwaysTrue,
        };
        let fold_above_max = |op: CmpOp| match op {
            CmpOp::Eq | CmpOp::Gt | CmpOp::Ge => TargetCmp::AlwaysFalse,
            CmpOp::Lt | CmpOp::Le | CmpOp::Ne => TargetCmp::AlwaysTrue,
        };
        let fold_discrete = |floor_i: i128,
                             is_exact: bool,
                             min_v: i128,
                             max_v: i128,
                             make: &dyn Fn(i128) -> Value|
         -> TargetCmp {
            if is_exact {
                if floor_i < min_v {
                    return fold_below_min(op);
                }
                if floor_i > max_v {
                    return fold_above_max(op);
                }
                return TargetCmp::Exact(make(floor_i));
            }
            let ceil_i = floor_i + 1;
            match op {
                CmpOp::Eq => TargetCmp::AlwaysFalse,
                CmpOp::Ne => TargetCmp::AlwaysTrue,
                CmpOp::Lt | CmpOp::Le => {
                    if floor_i < min_v {
                        TargetCmp::AlwaysFalse
                    } else if floor_i >= max_v {
                        TargetCmp::AlwaysTrue
                    } else {
                        TargetCmp::Bound {
                            value: make(floor_i),
                            op: CmpOp::Le,
                        }
                    }
                }
                CmpOp::Gt | CmpOp::Ge => {
                    if ceil_i > max_v {
                        TargetCmp::AlwaysFalse
                    } else if ceil_i <= min_v {
                        TargetCmp::AlwaysTrue
                    } else {
                        TargetCmp::Bound {
                            value: make(ceil_i),
                            op: CmpOp::Ge,
                        }
                    }
                }
            }
        };

        match self {
            DataType::Int16 | DataType::Int32 | DataType::Int64 => {
                let (min_v, max_v): (i128, i128) = match self {
                    DataType::Int16 => (i128::from(i16::MIN), i128::from(i16::MAX)),
                    DataType::Int32 => (i128::from(i32::MIN), i128::from(i32::MAX)),
                    DataType::Int64 => (i128::from(i64::MIN), i128::from(i64::MAX)),
                    _ => unreachable!(),
                };
                let make = |n: i128| match self {
                    DataType::Int16 => Value::Int16(i16::try_from(n).expect("in i16 range")),
                    DataType::Int32 => Value::Int32(i32::try_from(n).expect("in i32 range")),
                    DataType::Int64 => Value::Int64(i64::try_from(n).expect("in i64 range")),
                    _ => unreachable!(),
                };
                if let Some(n) = val.as_i64() {
                    return fold_discrete(i128::from(n), true, min_v, max_v, &make);
                }
                if let Value::Decimal(d) = val {
                    if d.scale() == 0 {
                        return fold_discrete(d.units(), true, min_v, max_v, &make);
                    }
                    let Some(&factor) = POW10.get(usize::from(d.scale())) else {
                        return TargetCmp::Unusable;
                    };
                    let q = d.units().div_euclid(factor);
                    let rem = d.units().rem_euclid(factor);
                    return fold_discrete(q, rem == 0, min_v, max_v, &make);
                }
                if let Some(f) = val.as_f64() {
                    if f.is_nan() {
                        return TargetCmp::Unusable;
                    }
                    if f.is_infinite() {
                        return if f.is_sign_positive() {
                            fold_above_max(op)
                        } else {
                            fold_below_min(op)
                        };
                    }
                    if let Some(exact) = val.try_coerce_cmp_literal(self) {
                        return TargetCmp::Exact(exact);
                    }
                    return TargetCmp::Unusable;
                }
                TargetCmp::Unusable
            }
            DataType::Decimal { precision, scale } => {
                let Some(max_u) = max_units(precision, scale) else {
                    return TargetCmp::Unusable;
                };
                let min_u = -max_u;
                let make = |u: i128| Value::Decimal(Decimal::from_raw(scale, u));
                let d = match val {
                    Value::Decimal(d) => *d,
                    v if v.as_i64().is_some() => {
                        let Ok(d) = Decimal::new(i128::from(v.as_i64().expect("int")), 0) else {
                            return TargetCmp::Unusable;
                        };
                        d
                    }
                    _ => return TargetCmp::Unusable,
                };
                if d.scale() <= scale {
                    let diff = usize::from(scale - d.scale());
                    let Some(&factor) = POW10.get(diff) else {
                        return TargetCmp::Unusable;
                    };
                    match d.units().checked_mul(factor) {
                        Some(scaled) => fold_discrete(scaled, true, min_u, max_u, &make),
                        None => {
                            if d.units() < 0 {
                                fold_below_min(op)
                            } else {
                                fold_above_max(op)
                            }
                        }
                    }
                } else {
                    let diff = usize::from(d.scale() - scale);
                    let Some(&factor) = POW10.get(diff) else {
                        return TargetCmp::Unusable;
                    };
                    let q = d.units().div_euclid(factor);
                    let rem = d.units().rem_euclid(factor);
                    fold_discrete(q, rem == 0, min_u, max_u, &make)
                }
            }
            DataType::Date => match val {
                Value::Timestamp(ts) | Value::Timestamptz(ts) => {
                    let days = i128::from(ts.micros().div_euclid(MICROS_PER_DAY));
                    let rem = ts.micros().rem_euclid(MICROS_PER_DAY);
                    let make =
                        |d: i128| Value::Date(Date(i32::try_from(d).expect("in date range")));
                    fold_discrete(
                        days,
                        rem == 0,
                        i128::from(Date::MIN.0),
                        i128::from(Date::MAX.0),
                        &make,
                    )
                }
                _ => TargetCmp::Unusable,
            },
            DataType::Timestamp => match val {
                Value::Date(d) => TargetCmp::Exact(Value::Timestamp(d.to_timestamp_micros())),
                Value::Timestamptz(t) => TargetCmp::Exact(Value::Timestamp(*t)),
                _ => TargetCmp::Unusable,
            },
            DataType::Timestamptz => match val {
                Value::Date(d) => TargetCmp::Exact(Value::Timestamptz(d.to_timestamp_micros())),
                Value::Timestamp(t) => TargetCmp::Exact(Value::Timestamptz(*t)),
                _ => TargetCmp::Unusable,
            },
            _ => TargetCmp::Unusable,
        }
    }
}

/// PostgreSQL 3-tier SQL coercion context (`parse_coerce.c`; `ADR-0026`, `ADR-0098`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoercionContext {
    /// Implicit coercion in expressions, operators, `CASE`/`COALESCE`/`UNION`.
    Implicit,
    /// Assignment coercion in `INSERT`, `UPDATE`, `ON CONFLICT`, `DEFAULT`, `COPY`.
    Assignment,
    /// Explicit `CAST(x AS T)` / `x::T`.
    Explicit,
}

/// Outcome of rewriting a column comparison `col <op> val` into the column's own [`DataType`]
/// for index / primary-key / zone-map pushdown (`ADR-0026`, `ADR-0098`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetCmp {
    /// `val` converts losslessly to the column's exact type; `col <op> value` is exact.
    Exact(Value),
    /// Fractional or narrower-domain value tightened to an exact target bound `col <op> value`.
    Bound {
        /// Tightened bound value admitted by the column's type.
        value: Value,
        /// Effective comparison operator (`Le` or `Ge`).
        op: crate::ast::CmpOp,
    },
    /// Every non-NULL value of the column fails the predicate (predicate is identically false).
    AlwaysFalse,
    /// Every non-NULL value of the column satisfies the predicate (no index bound; keep residual).
    AlwaysTrue,
    /// Predicate cannot be rewritten into the column's type (fall back to row evaluator).
    Unusable,
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn bytes_to_pg_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("\\x");
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

impl Value {
    /// Whether `self` is a negative numeric value or floating-point `NaN`.
    #[inline]
    pub fn is_negative_or_nan_numeric(&self) -> bool {
        match self {
            Value::Int16(n) => *n < 0,
            Value::Int32(n) => *n < 0,
            Value::Int64(n) => *n < 0,
            Value::Float32(f) => f.get().is_nan() || f.get() < 0.0,
            Value::Float64(f) => f.get().is_nan() || f.get() < 0.0,
            Value::Decimal(d) => d.units() < 0,
            _ => false,
        }
    }

    /// Microseconds since Unix epoch (`i128`) for temporal values (`Date` or `Timestamp`).
    #[inline]
    pub fn temporal_micros_i128(&self) -> Option<i128> {
        match self {
            Value::Date(d) => Some(i128::from(d.days()).saturating_mul(i128::from(MICROS_PER_DAY))),
            Value::Timestamp(t) | Value::Timestamptz(t) => Some(i128::from(t.micros())),
            _ => None,
        }
    }

    /// Formats a timestamp value in PostgreSQL UTC `timestamptz` text form (`...+00`).
    #[inline]
    pub fn format_pg_tz_str(&self) -> Option<String> {
        match self {
            Value::Timestamp(t) | Value::Timestamptz(t) => Some(t.format_pg_tz()),
            _ => None,
        }
    }

    /// Converts a numeric value (`Int16`/`Int32`/`Int64`/`Float32`/`Float64`/`Decimal`) to `f64`.
    #[inline]
    pub fn numeric_to_f64(&self) -> Option<f64> {
        match self {
            Value::Int16(n) => Some(f64::from(*n)),
            Value::Int32(n) => Some(f64::from(*n)),
            Value::Int64(n) => Some(*n as f64),
            Value::Float32(f) => Some(f64::from(f.get())),
            Value::Float64(f) => Some(f.get()),
            Value::Decimal(d) => Some(d.to_f64()),
            _ => None,
        }
    }

    /// Formats `self` in PostgreSQL v3 text wire format (`None` for SQL `NULL`).
    pub fn pg_text(&self) -> Option<String> {
        match self {
            Value::Null => None,
            Value::Bool(true) => Some("t".to_owned()),
            Value::Bool(false) => Some("f".to_owned()),
            Value::Int16(n) => Some(n.to_string()),
            Value::Int32(n) => Some(n.to_string()),
            Value::Int64(n) => Some(n.to_string()),
            Value::Float32(f) => Some(format_pg_f32(f.get())),
            Value::Float64(f) => Some(format_pg_f64(f.get())),
            Value::Text(s) => Some(s.as_ref().to_owned()),
            Value::Json(j) => Some(j.as_str().to_owned()),
            Value::Decimal(d) => Some(d.to_string()),
            Value::Date(d) => Some(d.to_string()),
            Value::Timestamp(t) => Some(t.format_pg()),
            Value::Timestamptz(t) => Some(t.format_pg_tz()),
            Value::Bytes(b) => Some(bytes_to_pg_hex(b)),
            Value::Uuid(b) => Some(format_uuid_bytes(b)),
            Value::Array(a) => Some(a.format_pg_text()),
        }
    }

    /// Formats `self` as a SQL literal expression that evaluates back to the same value for its
    /// column type (e.g., when materializing `ALTER TABLE ADD COLUMN` defaults across `TRUNCATE`).
    pub fn to_sql_literal(&self) -> String {
        match self {
            Value::Null => "NULL".to_owned(),
            Value::Bool(true) => "TRUE".to_owned(),
            Value::Bool(false) => "FALSE".to_owned(),
            Value::Int16(n) => n.to_string(),
            Value::Int32(n) => n.to_string(),
            Value::Int64(n) => n.to_string(),
            Value::Float32(f) => {
                let v = f.get();
                if !v.is_finite() {
                    format!("'{v}'")
                } else {
                    let s = v.to_string();
                    if s.contains(['e', 'E']) {
                        s
                    } else {
                        format!("{s}e0")
                    }
                }
            }
            Value::Float64(f) => {
                let v = f.get();
                if !v.is_finite() {
                    format!("'{v}'")
                } else {
                    let s = v.to_string();
                    if s.contains(['e', 'E']) {
                        s
                    } else {
                        format!("{s}e0")
                    }
                }
            }
            Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
            Value::Json(j) => format!("'{}'", j.as_str().replace('\'', "''")),
            Value::Decimal(d) => d.to_string(),
            Value::Date(d) => format!("'{d}'"),
            Value::Timestamp(t) => format!("'{t}'"),
            Value::Timestamptz(t) => format!("'{}'", t.format_pg_tz()),
            Value::Bytes(b) => format!("'{}'", bytes_to_pg_hex(b)),
            Value::Uuid(b) => format!("'{}'::uuid", format_uuid_bytes(b)),
            Value::Array(a) => format!("'{}'", a.format_pg_text().replace('\'', "''")),
        }
    }

    /// Encodes `self` in PostgreSQL v3 binary wire format (`None` for SQL `NULL`).
    pub fn pg_binary(&self) -> Option<Vec<u8>> {
        const PG_EPOCH_DAYS_OFFSET: i32 = 10_957;
        const PG_EPOCH_MICROS_OFFSET: i64 = 946_684_800_000_000;

        match self {
            Value::Null => None,
            Value::Bool(b) => Some(vec![u8::from(*b)]),
            Value::Int16(n) => Some(n.to_be_bytes().to_vec()),
            Value::Int32(n) => Some(n.to_be_bytes().to_vec()),
            Value::Int64(n) => Some(n.to_be_bytes().to_vec()),
            Value::Float32(f) => Some(f.get().to_be_bytes().to_vec()),
            Value::Float64(f) => Some(f.get().to_be_bytes().to_vec()),
            Value::Text(s) => Some(s.as_bytes().to_vec()),
            Value::Json(j) => Some(j.as_str().as_bytes().to_vec()),
            Value::Bytes(b) => Some(b.as_ref().to_vec()),
            Value::Uuid(b) => Some(b.to_vec()),
            Value::Date(d) => Some(
                d.days()
                    .saturating_sub(PG_EPOCH_DAYS_OFFSET)
                    .to_be_bytes()
                    .to_vec(),
            ),
            Value::Timestamp(t) | Value::Timestamptz(t) => Some(
                t.micros()
                    .saturating_sub(PG_EPOCH_MICROS_OFFSET)
                    .to_be_bytes()
                    .to_vec(),
            ),
            Value::Decimal(d) => {
                let mut buf = Vec::with_capacity(28);
                d.write_pg_binary(&mut buf);
                Some(buf)
            }
            Value::Array(a) => {
                let mut buf = Vec::new();
                a.encode_pg_binary(a.elem_type().to_data_type(), &mut buf)
                    .ok()?;
                Some(buf)
            }
        }
    }

    /// Appends `self` in PostgreSQL v3 text wire format to `out`, returning `false` for SQL `NULL`.
    pub fn write_pg_text(&self, out: &mut Vec<u8>) -> bool {
        use std::io::Write as _;
        match self {
            Value::Null => return false,
            Value::Bool(true) => out.push(b't'),
            Value::Bool(false) => out.push(b'f'),
            Value::Int16(n) => {
                let _ = write!(out, "{n}");
            }
            Value::Int32(n) => {
                let _ = write!(out, "{n}");
            }
            Value::Int64(n) => {
                let _ = write!(out, "{n}");
            }
            Value::Float32(f) => {
                out.extend_from_slice(format_pg_f32(f.get()).as_bytes());
            }
            Value::Float64(f) => {
                out.extend_from_slice(format_pg_f64(f.get()).as_bytes());
            }
            Value::Text(s) => out.extend_from_slice(s.as_bytes()),
            Value::Json(j) => out.extend_from_slice(j.as_str().as_bytes()),
            Value::Decimal(d) => {
                let _ = write!(out, "{d}");
            }
            Value::Date(d) => {
                let _ = write!(out, "{d}");
            }
            Value::Timestamp(t) => {
                out.extend_from_slice(t.format_pg().as_bytes());
            }
            Value::Timestamptz(t) => {
                out.extend_from_slice(t.format_pg_tz().as_bytes());
            }
            Value::Bytes(b) => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.extend_from_slice(b"\\x");
                out.reserve(b.len() * 2);
                for &byte in b.iter() {
                    out.push(HEX[(byte >> 4) as usize]);
                    out.push(HEX[(byte & 0x0F) as usize]);
                }
            }
            Value::Uuid(b) => {
                out.extend_from_slice(format_uuid_bytes(b).as_bytes());
            }
            Value::Array(a) => {
                out.extend_from_slice(a.format_pg_text().as_bytes());
            }
        }
        true
    }

    /// Appends `self` in PostgreSQL v3 binary wire format to `out`, returning `false` for SQL `NULL`.
    pub fn write_pg_binary(&self, out: &mut Vec<u8>) -> bool {
        const PG_EPOCH_DAYS_OFFSET: i32 = 10_957;
        const PG_EPOCH_MICROS_OFFSET: i64 = 946_684_800_000_000;

        match self {
            Value::Null => return false,
            Value::Bool(b) => out.push(u8::from(*b)),
            Value::Int16(n) => out.extend_from_slice(&n.to_be_bytes()),
            Value::Int32(n) => out.extend_from_slice(&n.to_be_bytes()),
            Value::Int64(n) => out.extend_from_slice(&n.to_be_bytes()),
            Value::Float32(f) => out.extend_from_slice(&f.get().to_be_bytes()),
            Value::Float64(f) => out.extend_from_slice(&f.get().to_be_bytes()),
            Value::Text(s) => out.extend_from_slice(s.as_bytes()),
            Value::Json(j) => out.extend_from_slice(j.as_str().as_bytes()),
            Value::Bytes(b) => out.extend_from_slice(b.as_ref()),
            Value::Uuid(b) => out.extend_from_slice(b),
            Value::Date(d) => {
                out.extend_from_slice(&d.days().saturating_sub(PG_EPOCH_DAYS_OFFSET).to_be_bytes())
            }
            Value::Timestamp(t) | Value::Timestamptz(t) => out.extend_from_slice(
                &t.micros()
                    .saturating_sub(PG_EPOCH_MICROS_OFFSET)
                    .to_be_bytes(),
            ),
            Value::Decimal(d) => d.write_pg_binary(out),
            Value::Array(a) => {
                let start = out.len();
                if a.encode_pg_binary(a.elem_type().to_data_type(), out)
                    .is_err()
                {
                    out.truncate(start);
                    return false;
                }
            }
        }
        true
    }

    /// The borrowed physical value (ADR-0026 decision 2): decimals whose units fit in `i64` yield
    /// `Physical::I64`; wider decimals and `Uuid` yield `Physical::I128`. Use [`Value::physical_for`]
    /// when matching a column's declared [`DataType`].
    #[inline]
    pub fn physical(&self) -> Physical<'_> {
        match self {
            Value::Null => Physical::Null,
            Value::Bool(b) => Physical::Bool(*b),
            Value::Int16(n) => Physical::I16(*n),
            Value::Int32(n) => Physical::I32(*n),
            Value::Int64(n) => Physical::I64(*n),
            Value::Float32(x) => Physical::F32(*x),
            Value::Float64(x) => Physical::F64(*x),
            Value::Text(s) => Physical::Text(s),
            Value::Json(j) => Physical::Json(j),
            Value::Decimal(d) => {
                let u = d.units();
                match i64::try_from(u) {
                    Ok(n) => Physical::I64(n),
                    Err(_) => Physical::I128(u),
                }
            }
            Value::Date(d) => Physical::I64(i64::from(d.0)),
            Value::Timestamp(t) | Value::Timestamptz(t) => Physical::I64(t.0),
            Value::Bytes(b) => Physical::Bytes(b),
            Value::Uuid(b) => Physical::I128(uuid_to_i128(*b)),
            Value::Array(a) => Physical::Array(a),
        }
    }

    /// The borrowed physical value matching column type `t` (`ADR-0026`): widens `Physical::I64`
    /// to `Physical::I128` when `t.physical() == PhysicalType::I128` so small-magnitude values in
    /// wide `Decimal(p > 18, s)` columns produce `Physical::I128`.
    #[inline]
    pub fn physical_for(&self, t: DataType) -> Physical<'_> {
        match (self.physical(), t.physical()) {
            (Physical::I64(n), PhysicalType::I128) => Physical::I128(i128::from(n)),
            (p, _) => p,
        }
    }

    /// The value of type `t` whose physical value is `p` (`Physical::Null` gives `Null`).
    ///
    /// # Panics
    ///
    /// Debug builds panic if `p` is not of `t`'s physical type or out of `t`'s range (the
    /// caller read it from storage of that type); release builds clamp nothing and build the
    /// value as is.
    #[inline]
    pub fn from_physical(t: DataType, p: Physical<'_>) -> Value {
        match (t, p) {
            (_, Physical::Null) => Value::Null,
            (DataType::Int16, Physical::I16(n)) => Value::Int16(n),
            (DataType::Int32, Physical::I32(n)) => Value::Int32(n),
            (DataType::Int64, Physical::I64(n)) => Value::Int64(n),
            (DataType::Decimal { precision, scale }, Physical::I64(units))
                if precision <= MAX_NARROW_DECIMAL_PRECISION =>
            {
                let units = i128::from(units);
                debug_assert!(Decimal::new(units, scale).is_ok(), "decimal in range");
                Value::Decimal(Decimal::from_raw(scale, units))
            }
            (DataType::Decimal { precision, scale }, Physical::I128(units))
                if precision > MAX_NARROW_DECIMAL_PRECISION =>
            {
                debug_assert!(Decimal::new(units, scale).is_ok(), "decimal in range");
                Value::Decimal(Decimal::from_raw(scale, units))
            }
            (DataType::Uuid, Physical::I128(n)) => Value::Uuid(i128_to_uuid(n)),
            (DataType::Date, Physical::I64(days)) => {
                debug_assert!(
                    i32::try_from(days).is_ok_and(|d| Date::from_days(d).is_ok()),
                    "date in range"
                );
                #[allow(clippy::cast_possible_truncation)]
                Value::Date(Date(days as i32))
            }
            (DataType::Timestamp, Physical::I64(us)) => {
                debug_assert!(
                    TimestampMicros::from_micros(us).is_ok(),
                    "timestamp in range"
                );
                Value::Timestamp(TimestampMicros(us))
            }
            (DataType::Timestamptz, Physical::I64(us)) => {
                debug_assert!(
                    TimestampMicros::from_micros(us).is_ok(),
                    "timestamptz in range"
                );
                Value::Timestamptz(TimestampMicros(us))
            }
            (DataType::Float32, Physical::F32(x)) => Value::Float32(x),
            (DataType::Float64, Physical::F64(x)) => Value::Float64(x),
            (DataType::Bool, Physical::Bool(b)) => Value::Bool(b),
            (DataType::Text, Physical::Text(s)) => Value::text(s),
            (DataType::Array(_), Physical::Array(a)) => Value::Array(a.clone()),
            (DataType::Json, Physical::Json(j)) => Value::Json(j.clone()),
            (DataType::Bytes, Physical::Bytes(b)) => Value::bytes(b),
            (t, p) => panic!("{p:?} is not a physical value of {t:?}"),
        }
    }

    /// The value of type `t` whose physical value is `p`, or `None` if `p` is not of `t`'s
    /// physical type or `t` does not admit the value (a decimal beyond its precision, a date or
    /// timestamp out of range): the check of storage decoders, which read integers of any
    /// `I64` or `I128` type and must refuse those that are no value of the column's type.
    #[inline]
    pub fn try_from_physical(t: DataType, p: Physical<'_>) -> Option<Value> {
        let v = match (t, p) {
            (_, Physical::Null) => return Some(Value::Null),
            (DataType::Decimal { precision, scale }, Physical::I64(units))
                if precision <= MAX_NARROW_DECIMAL_PRECISION =>
            {
                Value::Decimal(Decimal::new(i128::from(units), scale).ok()?)
            }
            (DataType::Decimal { precision, scale }, Physical::I128(units))
                if precision > MAX_NARROW_DECIMAL_PRECISION =>
            {
                Value::Decimal(Decimal::new(units, scale).ok()?)
            }
            (DataType::Date, Physical::I64(days)) => {
                Value::Date(Date::from_days(i32::try_from(days).ok()?).ok()?)
            }
            (DataType::Timestamp, Physical::I64(us)) => {
                Value::Timestamp(TimestampMicros::from_micros(us).ok()?)
            }
            (DataType::Timestamptz, Physical::I64(us)) => {
                Value::Timestamptz(TimestampMicros::from_micros(us).ok()?)
            }
            (DataType::Int16, Physical::I16(_))
            | (DataType::Int32, Physical::I32(_))
            | (DataType::Int64, Physical::I64(_))
            | (DataType::Float32, Physical::F32(_))
            | (DataType::Float64, Physical::F64(_))
            | (DataType::Bool, Physical::Bool(_))
            | (DataType::Text, Physical::Text(_))
            | (DataType::Array(_), Physical::Array(_))
            | (DataType::Uuid, Physical::I128(_))
            | (DataType::Json, Physical::Json(_))
            | (DataType::Bytes, Physical::Bytes(_)) => Value::from_physical(t, p),
            _ => return None,
        };
        t.admits(&v).then_some(v)
    }

    /// The value as a literal in a plan's text (`EXPLAIN`): `NULL`, `true`, `3`, the float's
    /// `Debug` form, `'text'`, `json'…'`, `decimal'12.50'`, `date'2024-10-04'`,
    /// `timestamp'2024-10-04T12:00:00'`, `timestamptz'2024-10-04 12:00:00+00'`, `bytes'\x...'`,
    /// `uuid'...'`, `array'{...}'`.
    pub fn literal_text(&self) -> String {
        match self {
            Value::Null => "NULL".to_owned(),
            Value::Bool(b) => b.to_string(),
            Value::Int16(i) => i.to_string(),
            Value::Int32(i) => i.to_string(),
            Value::Int64(i) => i.to_string(),
            Value::Float32(f) => format!("{:?}", f.get()),
            Value::Float64(f) => format!("{:?}", f.get()),
            Value::Text(s) => format!("'{s}'"),
            Value::Json(j) => format!("json'{}'", j.as_str()),
            Value::Decimal(d) => format!("decimal'{d}'"),
            Value::Date(d) => format!("date'{d}'"),
            Value::Timestamp(t) => format!("timestamp'{t}'"),
            Value::Timestamptz(t) => format!("timestamptz'{}'", t.format_pg_tz()),
            Value::Bytes(b) => format!("bytes'{}'", bytes_to_pg_hex(b)),
            Value::Uuid(b) => format!("uuid'{}'", format_uuid_bytes(b)),
            Value::Array(a) => format!("array'{}'", a.format_pg_text()),
        }
    }

    /// The decimal value `units × 10^-scale`.
    ///
    /// # Errors
    ///
    /// `InvalidValue` above 38 digits or for a scale above 38.
    pub fn decimal(units: i128, scale: u8) -> Result<Value> {
        Decimal::new(units, scale).map(Value::Decimal)
    }

    /// Wraps an already-validated [`Decimal`] in a [`Value`] (`ADR-0026`).
    #[must_use]
    pub const fn from_decimal(d: Decimal) -> Value {
        Value::Decimal(d)
    }

    /// Converts a `Decimal` or integer [`Value`] to an exact [`Decimal`] (`ADR-0026`).
    #[must_use]
    pub fn to_decimal(&self) -> Option<Decimal> {
        match *self {
            Value::Decimal(d) => Some(d),
            Value::Int16(n) => Decimal::new(i128::from(n), 0).ok(),
            Value::Int32(n) => Decimal::new(i128::from(n), 0).ok(),
            Value::Int64(n) => Decimal::new(i128::from(n), 0).ok(),
            _ => None,
        }
    }

    /// Parses an untyped SQL fixed-point decimal literal into `Value::Decimal` (`ADR-0026`).
    pub fn parse_decimal_untyped(text: &str) -> Result<Value> {
        Decimal::parse_untyped(text).map(Value::Decimal)
    }

    /// Parses an untyped SQL fixed-point decimal literal with optional negation (`ADR-0026`).
    pub fn parse_decimal_untyped_signed(text: &str, negate: bool) -> Result<Value> {
        Decimal::parse_untyped_signed(text, negate).map(Value::Decimal)
    }

    /// Type-checked SQL comparison (`NULL` propagates as `Ok(None)`, mixed numeric values compare
    /// accurately across `Int16`, `Int32`, `Int64`, `Float32`, `Float64`, and `Decimal`, and
    /// incompatible types return [`Error::InvalidQuery`]; ADR-0026).
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidQuery` when `self` and `other` are non-NULL values of incompatible
    /// [`TypeKind`]s.
    pub fn sql_cmp_mixed(&self, other: &Self) -> Result<Option<std::cmp::Ordering>> {
        if *self == Value::Null || *other == Value::Null {
            return Ok(None);
        }
        if let (Some(a), Some(b)) = (self.as_i64(), other.as_i64()) {
            return Ok(Some(a.cmp(&b)));
        }
        if let (Some(a), Some(b)) = (self.as_f64(), other.as_f64()) {
            return Ok(Some(F64::new(a).cmp(&F64::new(b))));
        }
        if let (Some(i), Some(f)) = (self.as_i64(), other.as_f64()) {
            return Ok(cmp_i64_f64(i, f));
        }
        if let (Some(f), Some(i)) = (self.as_f64(), other.as_i64()) {
            return Ok(cmp_i64_f64(i, f).map(std::cmp::Ordering::reverse));
        }
        if let (Some(i), Value::Decimal(d)) = (self.as_i64(), other) {
            let id = Decimal::new(i128::from(i), 0).expect("i64 fits 38 digits");
            return Ok(Some(id.cmp_mixed(*d)));
        }
        if let (Value::Decimal(d), Some(i)) = (self, other.as_i64()) {
            let id = Decimal::new(i128::from(i), 0).expect("i64 fits 38 digits");
            return Ok(Some(d.cmp_mixed(id)));
        }
        if let (Value::Decimal(d), Some(f)) = (self, other.as_f64()) {
            return Ok(Some(F64::new(canonical_dec_to_f64(*d)).cmp(&F64::new(f))));
        }
        if let (Some(f), Value::Decimal(d)) = (self.as_f64(), other) {
            return Ok(Some(F64::new(f).cmp(&F64::new(canonical_dec_to_f64(*d)))));
        }
        match (self, other) {
            (Value::Date(d), Value::Timestamp(t) | Value::Timestamptz(t)) => {
                let dt = TimestampMicros(i64::from(d.days()) * MICROS_PER_DAY);
                return Ok(Some(dt.cmp(t)));
            }
            (Value::Timestamp(t) | Value::Timestamptz(t), Value::Date(d)) => {
                let dt = TimestampMicros(i64::from(d.days()) * MICROS_PER_DAY);
                return Ok(Some(t.cmp(&dt)));
            }
            (
                Value::Timestamp(a) | Value::Timestamptz(a),
                Value::Timestamp(b) | Value::Timestamptz(b),
            ) => {
                return Ok(Some(a.cmp(b)));
            }
            (Value::Array(a), Value::Array(b)) => {
                return a.cmp_mixed(b).map(Some);
            }
            _ => {}
        }
        let (Some(at), Some(bt)) = (DataType::of_literal(self), DataType::of_literal(other)) else {
            return Ok(None);
        };
        if at.kind() != bt.kind() {
            return Err(Error::InvalidQuery {
                message: format!("comparison of {at:?} with {bt:?}"),
            });
        }
        Ok(self.sql_cmp(other))
    }

    /// Total ordering for `ORDER BY` over non-NULL values, comparing mixed-scale `Decimal`s and
    /// cross-numeric values numerically while falling back to `Ord::cmp` for all other variants
    /// (`ADR-0026`).
    pub fn sql_order_cmp(&self, other: &Self) -> std::cmp::Ordering {
        if let (Some(a), Some(b)) = (self.as_i64(), other.as_i64()) {
            return a.cmp(&b);
        }
        if let (Some(a), Some(b)) = (self.as_f64(), other.as_f64()) {
            return F64::new(a).cmp(&F64::new(b));
        }
        if let (Some(i), Value::Decimal(d)) = (self.as_i64(), other) {
            let id = Decimal::new(i128::from(i), 0).expect("i64 fits 38 digits");
            return id.cmp_mixed(*d);
        }
        if let (Value::Decimal(d), Some(i)) = (self, other.as_i64()) {
            let id = Decimal::new(i128::from(i), 0).expect("i64 fits 38 digits");
            return d.cmp_mixed(id);
        }
        if let (Some(i), Some(f)) = (self.as_i64(), other.as_f64()) {
            return cmp_i64_f64(i, f).unwrap_or(std::cmp::Ordering::Equal);
        }
        if let (Some(f), Some(i)) = (self.as_f64(), other.as_i64()) {
            return cmp_i64_f64(i, f)
                .map(std::cmp::Ordering::reverse)
                .unwrap_or(std::cmp::Ordering::Equal);
        }
        if let (Value::Decimal(d), Some(f)) = (self, other.as_f64()) {
            return cmp_decimal_f64(*d, f);
        }
        if let (Some(f), Value::Decimal(d)) = (self.as_f64(), other) {
            return cmp_decimal_f64(*d, f).reverse();
        }
        match (self, other) {
            (Value::Decimal(dx), Value::Decimal(dy)) => dx.cmp_mixed(*dy),
            (Value::Date(d), Value::Timestamp(t) | Value::Timestamptz(t)) => {
                d.to_timestamp_micros().cmp(t)
            }
            (Value::Timestamp(t) | Value::Timestamptz(t), Value::Date(d)) => {
                t.cmp(&d.to_timestamp_micros())
            }
            (
                Value::Timestamp(a) | Value::Timestamptz(a),
                Value::Timestamp(b) | Value::Timestamptz(b),
            ) => a.cmp(b),
            (Value::Array(a), Value::Array(b)) => a.order_cmp(b),
            _ => self.cmp(other),
        }
    }

    /// Scale- and numeric-representation-invariant SQL set equality for `DISTINCT`, `GROUP BY`,
    /// `COUNT/SUM/AVG(DISTINCT)`, and `UNION` deduplication (`1 == 1.0 == 1.00`, `-0.0 == 0.0`,
    /// `DATE '2024-01-01' == TIMESTAMP '2024-01-01 00:00:00'`, `NULL == NULL` in set semantics;
    /// `ADR-0026`).
    ///
    /// Uses exact mathematical comparison across integer, decimal, and float types (and injective
    /// midnight promotion from `Date` to `Timestamp`) so equality is reflexive, symmetric,
    /// transitive, and consistent with [`Self::sql_set_hash`].
    pub fn sql_set_eq(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (self.as_i64(), other.as_i64()) {
            return a == b;
        }
        if let (Some(a), Some(b)) = (self.as_f64(), other.as_f64()) {
            return F64::new(a) == F64::new(b);
        }
        if let (Some(i), Value::Decimal(d)) = (self.as_i64(), other) {
            return d.canonical_key() == (0, i128::from(i));
        }
        if let (Value::Decimal(d), Some(i)) = (self, other.as_i64()) {
            return d.canonical_key() == (0, i128::from(i));
        }
        if let (Some(i), Some(f)) = (self.as_i64(), other.as_f64()) {
            return cmp_i64_f64(i, f) == Some(std::cmp::Ordering::Equal);
        }
        if let (Some(f), Some(i)) = (self.as_f64(), other.as_i64()) {
            return cmp_i64_f64(i, f) == Some(std::cmp::Ordering::Equal);
        }
        if let (Value::Decimal(d), Some(f)) = (self, other.as_f64()) {
            return !f.is_nan() && cmp_decimal_f64(*d, f) == std::cmp::Ordering::Equal;
        }
        if let (Some(f), Value::Decimal(d)) = (self.as_f64(), other) {
            return !f.is_nan() && cmp_decimal_f64(*d, f) == std::cmp::Ordering::Equal;
        }
        match (self, other) {
            (Value::Decimal(da), Value::Decimal(db)) => da.canonical_key() == db.canonical_key(),
            (Value::Date(d), Value::Timestamp(t) | Value::Timestamptz(t))
            | (Value::Timestamp(t) | Value::Timestamptz(t), Value::Date(d)) => {
                d.to_timestamp_micros() == *t
            }
            (
                Value::Timestamp(a) | Value::Timestamptz(a),
                Value::Timestamp(b) | Value::Timestamptz(b),
            ) => a == b,
            (Value::Array(a), Value::Array(b)) => a.sql_set_eq(b),
            _ => self == other,
        }
    }

    /// Scale- and numeric-representation-invariant hash consistent with [`Self::sql_set_eq`] for
    /// `DISTINCT` / `GROUP BY` / `UNION` hash tables (`ADR-0026`).
    #[allow(clippy::cast_precision_loss)]
    pub fn sql_set_hash<H: std::hash::Hasher>(&self, state: &mut H) {
        use std::hash::Hash;
        match self {
            Value::Int16(i) => {
                0xDE_u8.hash(state);
                F64::new(f64::from(*i)).hash(state);
            }
            Value::Int32(i) => {
                0xDE_u8.hash(state);
                F64::new(f64::from(*i)).hash(state);
            }
            Value::Int64(i) => {
                0xDE_u8.hash(state);
                F64::new(*i as f64).hash(state);
            }
            Value::Decimal(d) => {
                0xDE_u8.hash(state);
                F64::new(canonical_dec_to_f64(*d)).hash(state);
            }
            Value::Float32(f) => {
                0xDE_u8.hash(state);
                F64::new(f64::from(f.get())).hash(state);
            }
            Value::Float64(f) => {
                0xDE_u8.hash(state);
                f.hash(state);
            }
            Value::Date(d) => {
                0xDF_u8.hash(state);
                d.to_timestamp_micros().hash(state);
            }
            Value::Timestamp(t) | Value::Timestamptz(t) => {
                0xDF_u8.hash(state);
                t.hash(state);
            }
            Value::Array(a) => a.sql_set_hash(state),
            other => other.hash(state),
        }
    }

    /// Converts a [`Value::Decimal`] to its canonical IEEE-754 `f64` representation for
    /// mixed `Decimal` vs `Float64` comparisons (`ADR-0026`); returns `None` for non-decimal
    /// values.
    pub fn decimal_to_f64(&self) -> Option<F64> {
        match self {
            Value::Decimal(d) => Some(F64::new(canonical_dec_to_f64(*d))),
            _ => None,
        }
    }

    /// Coerces `self` to `target` along the numeric promotion lattice (`Int16 -> Int32 -> Int64
    /// -> Decimal -> Float32/Float64`, plus `Decimal` scale widening and `Date -> Timestamp`
    /// midnight promotion; ADR-0026). `Value::Null` and already-admitted values pass through
    /// unchanged.
    ///
    /// # Errors
    ///
    /// Returns `InvalidValue` if `self` cannot be represented as `target` without loss or
    /// overflow.
    #[allow(clippy::cast_precision_loss)]
    pub fn coerce_to_type(self, target: DataType) -> Result<Value> {
        if self == Value::Null || target.admits(&self) {
            return Ok(self);
        }
        if let Some(n) = self.as_i64() {
            return match target {
                DataType::Int16 => i16::try_from(n)
                    .map(Value::Int16)
                    .map_err(|_| Error::NumericOverflow),
                DataType::Int32 => i32::try_from(n)
                    .map(Value::Int32)
                    .map_err(|_| Error::NumericOverflow),
                DataType::Int64 => Ok(Value::Int64(n)),
                DataType::Decimal { scale, .. } => {
                    let Some(&factor) = POW10.get(usize::from(scale)) else {
                        return Err(invalid_value(format!("integer {n} overflows {target:?}")));
                    };
                    let scaled = i128::from(n)
                        .checked_mul(factor)
                        .filter(|u| u.unsigned_abs() <= MAX_UNITS_U128)
                        .ok_or_else(|| {
                            invalid_value(format!("integer {n} overflows {target:?}"))
                        })?;
                    let v = Value::Decimal(Decimal::new(scaled, scale)?);
                    if target.admits(&v) {
                        Ok(v)
                    } else {
                        Err(invalid_value(format!("integer {n} overflows {target:?}")))
                    }
                }
                DataType::Float32 => Ok(Value::float32(n as f32)),
                DataType::Float64 => Ok(Value::float(n as f64)),
                other => Err(invalid_value(format!(
                    "cannot coerce {self:?} to {other:?}"
                ))),
            };
        }
        match (self, target) {
            (Value::Decimal(d), DataType::Decimal { scale, .. }) => {
                let rescaled = Value::Decimal(d.rescale(scale)?);
                if target.admits(&rescaled) {
                    Ok(rescaled)
                } else {
                    Err(invalid_value(format!("decimal {d} overflows {target:?}")))
                }
            }
            (Value::Float32(f), DataType::Float64) => Ok(Value::float(f64::from(f.get()))),
            (Value::Decimal(d), DataType::Float32) => {
                let f = d.to_f64() as f32;
                if !f.is_finite() {
                    Err(Error::NumericOverflow)
                } else {
                    Ok(Value::float32(f))
                }
            }
            (Value::Decimal(d), DataType::Float64) => Ok(Value::float(d.to_f64())),
            (Value::Date(d), DataType::Timestamp) => Ok(Value::Timestamp(d.to_timestamp_micros())),
            (Value::Date(d), DataType::Timestamptz) => {
                Ok(Value::Timestamptz(d.to_timestamp_micros()))
            }
            (Value::Timestamp(t), DataType::Timestamptz) => Ok(Value::Timestamptz(t)),
            (Value::Timestamptz(t), DataType::Timestamp) => Ok(Value::Timestamp(t)),
            (other, target) => Err(invalid_value(format!(
                "cannot coerce {other:?} to {target:?}"
            ))),
        }
    }

    /// Coerces numeric values along integer widths, float widths, or to a target `Decimal` /
    /// `Float32` / `Float64` column type during SQL `INSERT`/`UPDATE`/`DEFAULT`, rounding excess
    /// decimal fractional digits half away from zero (`ADR-0026`). Lossy float/decimal-to-integer
    /// conversions and non-numeric values are returned unchanged so normal schema validation
    /// reports `TypeMismatch`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NumericOverflow`] (`22003`) if a numeric value overflows the target
    /// integer, `Float32`, or `Decimal` range, or [`Error::InvalidValue`] (`22P02`) for
    /// non-finite floats into `Decimal`.
    #[allow(clippy::cast_precision_loss)]
    pub fn coerce_numeric_literal(self, target: DataType) -> Result<Value> {
        if self == Value::Null || target.admits(&self) {
            return Ok(self);
        }
        if let Some(n) = self.as_i64() {
            return match target {
                DataType::Int16 => i16::try_from(n)
                    .map(Value::Int16)
                    .map_err(|_| Error::NumericOverflow),
                DataType::Int32 => i32::try_from(n)
                    .map(Value::Int32)
                    .map_err(|_| Error::NumericOverflow),
                DataType::Int64 => Ok(Value::Int64(n)),
                DataType::Float32 => Ok(Value::float32(n as f32)),
                DataType::Float64 => Ok(Value::float(n as f64)),
                DataType::Decimal { precision, scale } => {
                    Decimal::parse_rounded(&n.to_string(), precision, scale).map(Value::Decimal)
                }
                _ => Ok(self),
            };
        }
        match (self, target) {
            (Value::Float32(f), DataType::Float64) => Ok(Value::float(f64::from(f.get()))),
            (Value::Float64(f), DataType::Float32) => {
                let x = f.get();
                let narrowed = x as f32;
                if x.is_finite() && !narrowed.is_finite() {
                    Err(Error::NumericOverflow)
                } else {
                    Ok(Value::float32(narrowed))
                }
            }
            (Value::Float32(f), DataType::Decimal { precision, scale }) => {
                let x = f64::from(f.get());
                if !x.is_finite() {
                    return Err(invalid_value(format!(
                        "cannot coerce non-finite float {} to {target:?}",
                        f.get()
                    )));
                }
                let s = f.get().to_string();
                if s.contains(['e', 'E']) {
                    let fixed = format!("{:.*}", usize::from(scale), x);
                    Decimal::parse_rounded(&fixed, precision, scale).map(Value::Decimal)
                } else {
                    Decimal::parse_rounded(&s, precision, scale).map(Value::Decimal)
                }
            }
            (Value::Float64(f), DataType::Decimal { precision, scale }) => {
                if !f.get().is_finite() {
                    return Err(invalid_value(format!(
                        "cannot coerce non-finite float {} to {target:?}",
                        f.get()
                    )));
                }
                let s = f.get().to_string();
                if s.contains(['e', 'E']) {
                    let fixed = format!("{:.*}", usize::from(scale), f.get());
                    Decimal::parse_rounded(&fixed, precision, scale).map(Value::Decimal)
                } else {
                    Decimal::parse_rounded(&s, precision, scale).map(Value::Decimal)
                }
            }
            (Value::Decimal(d), DataType::Decimal { scale, .. }) => {
                let rounded = Value::Decimal(d.round_to_scale(scale)?);
                if target.admits(&rounded) {
                    Ok(rounded)
                } else {
                    Err(Error::NumericOverflow)
                }
            }
            (Value::Decimal(d), DataType::Float32) => {
                let x = d.to_f64();
                let narrowed = x as f32;
                if x.is_finite() && !narrowed.is_finite() {
                    Err(Error::NumericOverflow)
                } else {
                    Ok(Value::float32(narrowed))
                }
            }
            (Value::Decimal(d), DataType::Float64) => Ok(Value::float(d.to_f64())),
            (other, _) => Ok(other),
        }
    }

    /// Single assignment-coercion barrier for `INSERT`, `UPDATE`, `ON CONFLICT`, `DEFAULT`, and
    /// `ALTER TABLE ADD COLUMN` (`ADR-0026`, `ADR-0098`).
    ///
    /// Coerces compatible numeric widths/scales, widens `Date` to `Timestamp`/`Timestamptz`, and
    /// validates/canonicalizes array values (e.g., `ARRAY[1, 2]` assigned to `INT[]`). Never
    /// implicitly parses arbitrary `Text` into `Uuid`, `Date`, `Timestamp`, `Int*`, etc. (untyped
    /// string literals are parsed at bind time before evaluation).
    pub fn coerce_for_assignment(self, target: DataType) -> Result<Value> {
        if self == Value::Null {
            return Ok(self);
        }
        if let (Value::Text(raw), DataType::Array(elem)) = (&self, target) {
            return Ok(Value::Array(crate::array_val::ArrayVal::parse_pg_text(
                elem, raw,
            )?));
        }
        if let (Value::Array(arr), DataType::Array(elem)) = (&self, target) {
            let elem_dt = elem.to_data_type();
            if arr.matches_elem_type(elem) && !matches!(elem, ArrayElemType::Decimal { .. }) {
                return Ok(self);
            }
            let mut coerced = Vec::with_capacity(arr.cardinality());
            for v in arr.iter() {
                coerced.push(v.coerce_for_assignment(elem_dt)?);
            }
            return Ok(Value::Array(crate::array_val::ArrayVal::from_values(
                elem,
                &arr.dims(),
                &arr.lbounds(),
                &coerced,
            )?));
        }
        if target.admits(&self) {
            return Ok(self);
        }
        match (self, target) {
            (Value::Date(d), DataType::Timestamp) => Ok(Value::Timestamp(d.to_timestamp_micros())),
            (Value::Date(d), DataType::Timestamptz) => {
                Ok(Value::Timestamptz(d.to_timestamp_micros()))
            }
            (Value::Timestamp(t), DataType::Timestamptz) => Ok(Value::Timestamptz(t)),
            (Value::Timestamptz(t), DataType::Timestamp) => Ok(Value::Timestamp(t)),
            (other, _) => other.coerce_numeric_literal(target),
        }
    }

    /// Losslessly coerces a comparison literal `self` to a column's `col_dt` so index and
    /// zone-map pushdowns apply directly (`float_col > 0`, `dec_col > 10`, `int_col > 1.0`).
    /// Returns `None` if `self` cannot be represented losslessly as `col_dt` (e.g. `int_col > 1.5`
    /// or `float_col = 2^53 + 1`), signaling that row-level `sql_cmp_mixed` evaluation is needed.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    pub fn try_coerce_cmp_literal(&self, col_dt: DataType) -> Option<Value> {
        if *self == Value::Null || col_dt.admits(self) {
            return Some(self.clone());
        }
        if let Some(n) = self.as_i64() {
            return match col_dt {
                DataType::Int16 => i16::try_from(n).ok().map(Value::Int16),
                DataType::Int32 => i32::try_from(n).ok().map(Value::Int32),
                DataType::Int64 => Some(Value::Int64(n)),
                DataType::Float32 => {
                    let f = n as f32;
                    if f.is_finite() && (f as i64) == n && i64::from(f as i32) == n {
                        Some(Value::float32(f))
                    } else {
                        None
                    }
                }
                DataType::Float64 => {
                    let f = n as f64;
                    if (f as i64) == n && n != i64::MAX {
                        Some(Value::float(f))
                    } else {
                        None
                    }
                }
                DataType::Decimal { .. } => Value::Int64(n).coerce_to_type(col_dt).ok(),
                _ => None,
            };
        }
        match (self, col_dt) {
            (Value::Decimal(d), DataType::Decimal { .. }) => {
                Value::Decimal(*d).coerce_to_type(col_dt).ok()
            }
            (Value::Decimal(d), DataType::Int16) => d
                .rescale(0)
                .ok()
                .and_then(|r| i16::try_from(r.units()).ok())
                .map(Value::Int16),
            (Value::Decimal(d), DataType::Int32) => d
                .rescale(0)
                .ok()
                .and_then(|r| i32::try_from(r.units()).ok())
                .map(Value::Int32),
            (Value::Decimal(d), DataType::Int64) => d
                .rescale(0)
                .ok()
                .and_then(|r| i64::try_from(r.units()).ok())
                .map(Value::Int64),
            (Value::Decimal(d), DataType::Float64) => Some(Value::float(d.to_f64())),
            (Value::Date(d), DataType::Timestamp) => {
                Some(Value::Timestamp(d.to_timestamp_micros()))
            }
            (Value::Date(d), DataType::Timestamptz) => {
                Some(Value::Timestamptz(d.to_timestamp_micros()))
            }
            (Value::Timestamp(t), DataType::Timestamptz) => Some(Value::Timestamptz(*t)),
            (Value::Timestamptz(t), DataType::Timestamp) => Some(Value::Timestamp(*t)),
            (Value::Float32(f), DataType::Float64) => Some(Value::float(f64::from(f.get()))),
            (Value::Float64(f), DataType::Float32) => {
                let x = f.get();
                let n = x as f32;
                if (x.is_nan() && n.is_nan()) || (f64::from(n) == x) {
                    Some(Value::float32(n))
                } else {
                    None
                }
            }
            (val, DataType::Int16 | DataType::Int32 | DataType::Int64)
                if val.as_f64().is_some() =>
            {
                let x = val.as_f64().expect("float");
                const MIN_F: f64 = -9_223_372_036_854_775_808.0;
                const MAX_EXCL_F: f64 = 9_223_372_036_854_775_808.0;
                if x.is_finite() && x.fract() == 0.0 && (MIN_F..MAX_EXCL_F).contains(&x) {
                    let i = x as i64;
                    if (i as f64) == x {
                        return match col_dt {
                            DataType::Int16 => i16::try_from(i).ok().map(Value::Int16),
                            DataType::Int32 => i32::try_from(i).ok().map(Value::Int32),
                            DataType::Int64 => Some(Value::Int64(i)),
                            _ => None,
                        };
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Evaluates binary arithmetic (`+`, `-`, `*`, `/`, `%`) across `Int64`, `Float64`, and
    /// `Decimal` with SQL `NULL` propagation and implicit numeric promotion (`Int64 -> Decimal ->
    /// Float64`; ADR-0026).
    ///
    /// # Errors
    ///
    /// Returns [`Error::DivisionByZero`] on division by zero, [`Error::InvalidQuery`] on
    /// non-numeric operands, [`Error::NumericOverflow`] on overflow, or [`Error::InvalidValue`]
    /// for non-finite floats.
    #[allow(clippy::cast_precision_loss)]
    pub fn eval_numeric_arith(op: NumericOp, lhs: Value, rhs: Value) -> Result<Value> {
        Self::eval_numeric_arith_to(op, lhs, rhs, None)
    }

    /// [`Self::eval_numeric_arith`] for an operation whose static type is `result`
    /// ([`DataType::arith_result`]): a decimal value has that type's scale (a quotient is
    /// divided to it, other results are rescaled exactly), as every value of one expression has
    /// one scale (ADR-0026).
    ///
    /// # Errors
    ///
    /// As [`Self::eval_numeric_arith`].
    #[allow(clippy::cast_precision_loss)]
    pub fn eval_numeric_arith_to(
        op: NumericOp,
        lhs: Value,
        rhs: Value,
        result: Option<DataType>,
    ) -> Result<Value> {
        let scale = match result {
            Some(DataType::Decimal { scale, .. }) => Some(scale),
            _ => None,
        };
        if lhs == Value::Null || rhs == Value::Null {
            return Ok(Value::Null);
        }
        let inv = |msg: String| Error::InvalidQuery { message: msg };
        match (lhs, rhs) {
            (Value::Int16(a), Value::Int16(b)) => {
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
                        if a == i16::MIN && b == -1 {
                            Some(0)
                        } else {
                            a.checked_rem(b)
                        }
                    }
                }
                .ok_or(Error::NumericOverflow)?;
                Ok(Value::Int16(res))
            }
            (Value::Int32(a), Value::Int32(b)) => eval_i32_op(op, a, b),
            (Value::Int16(a), Value::Int32(b)) => eval_i32_op(op, i32::from(a), b),
            (Value::Int32(a), Value::Int16(b)) => eval_i32_op(op, a, i32::from(b)),
            (l, r) if l.as_i64().is_some() && r.as_i64().is_some() => {
                let a = l.as_i64().expect("int");
                let b = r.as_i64().expect("int");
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
                        if a == i64::MIN && b == -1 {
                            Some(0)
                        } else {
                            a.checked_rem(b)
                        }
                    }
                }
                .ok_or(Error::NumericOverflow)?;
                Ok(Value::Int64(res))
            }
            (Value::Float32(a), Value::Float32(b)) => {
                let (a, b) = (a.get(), b.get());
                let res = match op {
                    NumericOp::Add => a + b,
                    NumericOp::Sub => a - b,
                    NumericOp::Mul => a * b,
                    NumericOp::Div => {
                        if b == 0.0 {
                            return Err(Error::DivisionByZero);
                        }
                        a / b
                    }
                    NumericOp::Rem => {
                        if b == 0.0 {
                            return Err(Error::DivisionByZero);
                        }
                        a % b
                    }
                };
                if a.is_finite() && b.is_finite() && !res.is_finite() {
                    return Err(Error::NumericOverflow);
                }
                Ok(Value::float32(res))
            }
            (Value::Decimal(a), Value::Decimal(b)) => eval_decimal_op(op, a, b, scale),
            (Value::Decimal(a), r) if r.as_i64().is_some() => {
                let b = r.as_i64().expect("int");
                let bd = Decimal::new(i128::from(b), 0).map_err(|_| Error::NumericOverflow)?;
                eval_decimal_op(op, a, bd, scale)
            }
            (l, Value::Decimal(b)) if l.as_i64().is_some() => {
                let a = l.as_i64().expect("int");
                let ad = Decimal::new(i128::from(a), 0).map_err(|_| Error::NumericOverflow)?;
                eval_decimal_op(op, ad, b, scale)
            }
            (l, r) if l.as_numeric_f64().is_some() && r.as_numeric_f64().is_some() => {
                let a = l.as_numeric_f64().expect("numeric");
                let b = r.as_numeric_f64().expect("numeric");
                let res = match op {
                    NumericOp::Add => a + b,
                    NumericOp::Sub => a - b,
                    NumericOp::Mul => a * b,
                    NumericOp::Div => {
                        if b == 0.0 {
                            return Err(Error::DivisionByZero);
                        }
                        a / b
                    }
                    NumericOp::Rem => {
                        if b == 0.0 {
                            return Err(Error::DivisionByZero);
                        }
                        a % b
                    }
                };
                if a.is_finite() && b.is_finite() && !res.is_finite() {
                    return Err(Error::NumericOverflow);
                }
                Ok(Value::float(res))
            }
            (l, r) => Err(inv(format!(
                "arithmetic {op:?} requires numeric operands, found {:?} and {:?}",
                DataType::of_literal(&l),
                DataType::of_literal(&r)
            ))),
        }
    }

    /// Evaluates SQL `ROUND(self, digits)` on integer, float (IEEE-754 ties-to-even,
    /// matching PostgreSQL `round(double precision)`), and `Decimal` (half away from zero,
    /// matching PostgreSQL `round(numeric)`) (`ADR-0026`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`] for non-numeric inputs or [`Error::NumericOverflow`] on
    /// overflow.
    pub fn eval_round(self, digits: i64) -> Result<Value> {
        match self {
            Value::Null => Ok(Value::Null),
            Value::Int16(n) => {
                let r = round_int(i64::from(n), digits)?;
                i16::try_from(r)
                    .map(Value::Int16)
                    .map_err(|_| Error::NumericOverflow)
            }
            Value::Int32(n) => {
                let r = round_int(i64::from(n), digits)?;
                i32::try_from(r)
                    .map(Value::Int32)
                    .map_err(|_| Error::NumericOverflow)
            }
            Value::Int64(n) => round_int(n, digits).map(Value::Int64),
            Value::Float32(f) => Value::float(f64::from(f.get())).eval_round(digits),
            Value::Float64(f) => {
                let x = f.get();
                if !x.is_finite() {
                    return Ok(Value::float(x));
                }
                let res = if digits == 0 {
                    x.round_ties_even()
                } else if digits > 0 {
                    let pow = i32::try_from(digits.min(308)).unwrap_or(308);
                    let factor = 10_f64.powi(pow);
                    let scaled = x * factor;
                    if scaled.is_finite() {
                        scaled.round_ties_even() / factor
                    } else {
                        x
                    }
                } else {
                    let abs_digits = digits.unsigned_abs();
                    if abs_digits > 308 {
                        0.0
                    } else {
                        let factor = 10_f64.powi(abs_digits as i32);
                        if factor.is_finite() {
                            (x / factor).round_ties_even() * factor
                        } else {
                            0.0
                        }
                    }
                };
                if !res.is_finite() {
                    return Err(Error::NumericOverflow);
                }
                Ok(Value::float(res))
            }
            Value::Decimal(d) => d.round(digits).map(Value::Decimal),
            other => Err(Error::InvalidQuery {
                message: format!(
                    "ROUND requires numeric argument, found {:?}",
                    DataType::of_literal(&other)
                ),
            }),
        }
    }

    /// Evaluates SQL `FLOOR(self)` on integer, float, and `Decimal` (`ADR-0026`).
    pub fn eval_floor(self) -> Result<Value> {
        match self {
            Value::Null => Ok(Value::Null),
            Value::Int16(n) => Ok(Value::Int16(n)),
            Value::Int32(n) => Ok(Value::Int32(n)),
            Value::Int64(n) => Ok(Value::Int64(n)),
            Value::Float32(f) => Ok(Value::float(f64::from(f.get()).floor())),
            Value::Float64(f) => Ok(Value::float(f.get().floor())),
            Value::Decimal(d) => d.floor().map(Value::Decimal),
            other => Err(Error::InvalidQuery {
                message: format!(
                    "FLOOR requires numeric argument, found {:?}",
                    DataType::of_literal(&other)
                ),
            }),
        }
    }

    /// Evaluates SQL `CEIL(self)` / `CEILING(self)` on integer, float, and `Decimal`
    /// (`ADR-0026`).
    pub fn eval_ceil(self) -> Result<Value> {
        match self {
            Value::Null => Ok(Value::Null),
            Value::Int16(n) => Ok(Value::Int16(n)),
            Value::Int32(n) => Ok(Value::Int32(n)),
            Value::Int64(n) => Ok(Value::Int64(n)),
            Value::Float32(f) => Ok(Value::float(f64::from(f.get()).ceil())),
            Value::Float64(f) => Ok(Value::float(f.get().ceil())),
            Value::Decimal(d) => d.ceil().map(Value::Decimal),
            other => Err(Error::InvalidQuery {
                message: format!(
                    "CEIL requires numeric argument, found {:?}",
                    DataType::of_literal(&other)
                ),
            }),
        }
    }

    /// Evaluates SQL `DATE_TRUNC(field, self)` on `Timestamp` and `Date` values, returning
    /// `Timestamp` (`Value::Null` propagates; ADR-0026).
    pub fn eval_date_trunc(&self, field: &str) -> Result<Value> {
        let (ts, is_tz) = match self {
            Value::Null => return Ok(Value::Null),
            Value::Timestamp(t) => (*t, false),
            Value::Timestamptz(t) => (*t, true),
            Value::Date(d) => (
                TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)?,
                false,
            ),
            other => {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "DATE_TRUNC requires Date or Timestamp argument, found {:?}",
                        DataType::of_literal(other)
                    ),
                });
            }
        };
        ts.date_trunc(field).map(|t| {
            if is_tz {
                Value::Timestamptz(t)
            } else {
                Value::Timestamp(t)
            }
        })
    }

    /// Evaluates SQL `EXTRACT(field FROM self)` / `DATE_PART(field, self)` on `Timestamp`,
    /// `Timestamptz`, and `Date` values, returning `Float64` (`Value::Null` propagates; ADR-0026).
    pub fn eval_extract(&self, field: &str) -> Result<Value> {
        let ts = match self {
            Value::Null => return Ok(Value::Null),
            Value::Timestamp(t) | Value::Timestamptz(t) => *t,
            Value::Date(d) => TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)?,
            other => {
                return Err(Error::InvalidQuery {
                    message: format!(
                        "EXTRACT/DATE_PART requires Date or Timestamp argument, found {:?}",
                        DataType::of_literal(other)
                    ),
                });
            }
        };
        ts.extract_field(field).map(Value::float)
    }

    /// Builds a UTC `Timestamptz` value from microseconds since Unix epoch (`CURRENT_TIMESTAMP` /
    /// `NOW()`).
    pub fn from_utc_micros(micros: i64) -> Result<Value> {
        TimestampMicros::from_micros(micros).map(Value::Timestamptz)
    }

    /// Builds a UTC `Date` value from microseconds since Unix epoch (`CURRENT_DATE`).
    pub fn date_from_utc_micros(micros: i64) -> Result<Value> {
        let days = micros.div_euclid(MICROS_PER_DAY);
        let days = i32::try_from(days)
            .map_err(|_| invalid_value(format!("UTC date {days} days out of range")))?;
        Date::from_days(days).map(Value::Date)
    }

    /// Casts `self` to an unconstrained PostgreSQL `NUMERIC` (bare `::numeric` / `CAST(x AS NUMERIC)`
    /// without `(precision, scale)`), preserving the input's exact natural scale (`ADR-0026`).
    pub fn cast_unbounded_numeric(&self) -> Result<Value> {
        match self {
            Value::Null => Ok(Value::Null),
            Value::Decimal(d) => Ok(Value::Decimal(*d)),
            Value::Int16(n) => Decimal::new(i128::from(*n), 0).map(Value::Decimal),
            Value::Int32(n) => Decimal::new(i128::from(*n), 0).map(Value::Decimal),
            Value::Int64(n) => Decimal::new(i128::from(*n), 0).map(Value::Decimal),
            Value::Float32(f) => {
                if !f.get().is_finite() {
                    return Err(invalid_value(format!(
                        "cannot cast non-finite float {} to NUMERIC",
                        f.get()
                    )));
                }
                Decimal::parse_untyped(&f.get().to_string()).map(Value::Decimal)
            }
            Value::Float64(f) => {
                if !f.get().is_finite() {
                    return Err(invalid_value(format!(
                        "cannot cast non-finite float {} to NUMERIC",
                        f.get()
                    )));
                }
                Decimal::parse_untyped(&f.get().to_string()).map(Value::Decimal)
            }
            Value::Text(s) => Decimal::parse_untyped(s.trim()).map(Value::Decimal),
            Value::Json(j) => match crate::json::json_to_scalar(j)? {
                Some(Value::Null) => Ok(Value::Null),
                Some(other) => other.cast_unbounded_numeric(),
                None => Err(invalid_value(format!(
                    "cannot cast JSON {} to NUMERIC",
                    j.as_str()
                ))),
            },
            other => Err(Error::InvalidQuery {
                message: format!("cannot CAST {:?} to NUMERIC", DataType::of_literal(other)),
            }),
        }
    }

    /// Handles `CAST` conversions involving `Decimal`, `Date`, or `Timestamp` (ADR-0026 type
    /// dispatch). Returns `None` when neither source nor target is one of those types.
    pub fn try_cast_special(&self, target: DataType) -> Option<Result<Value>> {
        match (self, target) {
            (Value::Decimal(d), DataType::Int16) => Some(
                d.round(0)
                    .and_then(|r| i16::try_from(r.units()).map_err(|_| Error::NumericOverflow))
                    .map(Value::Int16),
            ),
            (Value::Decimal(d), DataType::Int32) => Some(
                d.round(0)
                    .and_then(|r| i32::try_from(r.units()).map_err(|_| Error::NumericOverflow))
                    .map(Value::Int32),
            ),
            (Value::Decimal(d), DataType::Int64) => Some(
                d.round(0)
                    .and_then(|r| i64::try_from(r.units()).map_err(|_| Error::NumericOverflow))
                    .map(Value::Int64),
            ),
            (Value::Decimal(d), DataType::Float32) => Some({
                let x = d.to_f64();
                let f = x as f32;
                if x.is_finite() && !f.is_finite() {
                    Err(Error::NumericOverflow)
                } else {
                    Ok(Value::float32(f))
                }
            }),
            (Value::Decimal(d), DataType::Float64) => Some(Ok(Value::float(d.to_f64()))),
            (Value::Decimal(d), DataType::Decimal { .. }) => {
                let DataType::Decimal { scale, .. } = target else {
                    unreachable!()
                };
                let res = d.round(i64::from(scale)).and_then(|r| {
                    let r = if r.scale() < scale {
                        r.rescale(scale).map_err(|_| Error::NumericOverflow)?
                    } else {
                        r
                    };
                    let v = Value::Decimal(r);
                    if target.admits(&v) {
                        Ok(v)
                    } else {
                        Err(Error::NumericOverflow)
                    }
                });
                Some(res)
            }
            (val, DataType::Decimal { .. }) if val.as_i64().is_some() => Some(
                Value::Int64(val.as_i64().expect("int"))
                    .coerce_to_type(target)
                    .map_err(|_| Error::NumericOverflow),
            ),
            (Value::Float32(f), DataType::Decimal { precision, scale }) => {
                if !f.get().is_finite() {
                    return Some(Err(invalid_value(format!(
                        "cannot cast non-finite float {} to {target:?}",
                        f.get()
                    ))));
                }
                let text = f.get().to_string();
                Some(Decimal::parse_rounded(&text, precision, scale).map(Value::Decimal))
            }
            (Value::Float64(f), DataType::Decimal { precision, scale }) => {
                if !f.get().is_finite() {
                    return Some(Err(invalid_value(format!(
                        "cannot cast non-finite float {} to {target:?}",
                        f.get()
                    ))));
                }
                let text = f.get().to_string();
                Some(Decimal::parse_rounded(&text, precision, scale).map(Value::Decimal))
            }
            (Value::Date(d), DataType::Timestamp) => Some(
                TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)
                    .map(Value::Timestamp),
            ),
            (Value::Date(d), DataType::Timestamptz) => Some(
                TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY)
                    .map(Value::Timestamptz),
            ),
            (Value::Timestamp(t), DataType::Timestamptz) => Some(Ok(Value::Timestamptz(*t))),
            (Value::Timestamptz(t), DataType::Timestamp) => Some(Ok(Value::Timestamp(*t))),
            (Value::Timestamp(t) | Value::Timestamptz(t), DataType::Date) => {
                let days = t.micros().div_euclid(MICROS_PER_DAY);
                Some(
                    i32::try_from(days)
                        .map_err(|_| invalid_value("timestamp date out of range"))
                        .and_then(Date::from_days)
                        .map(Value::Date),
                )
            }
            _ => None,
        }
    }

    /// Formats a non-null value as PostgreSQL text for the given [`DataType`], preserving
    /// timezone suffixes for `DataType::Timestamptz`.
    pub fn format_text_for(&self, dt: DataType) -> String {
        let mut buf = Vec::new();
        if dt.write_pg_text_value(self, &mut buf) {
            String::from_utf8(buf).unwrap_or_default()
        } else {
            String::new()
        }
    }

    /// The result of an integer `SUM` folded with [`Value::sum_accum`]: an accumulator that
    /// passed `i64` only on the way is back to `Int64`; one still past it is `NumericOverflow`.
    ///
    /// # Errors
    ///
    /// `NumericOverflow` when the total does not fit `i64`.
    pub fn finish_int_sum(self) -> Result<Value> {
        match self {
            Value::Decimal(d) => i64::try_from(d.units())
                .map(Value::Int64)
                .map_err(|_| Error::NumericOverflow),
            other => Ok(other),
        }
    }

    /// Accumulates a non-null numeric value into a running `SUM` accumulator (`ADR-0026` type
    /// dispatch): integers widen to `Int64` (with temporary `Decimal` overflow tracking finished
    /// by [`Self::finish_int_sum`]), `Float32` sums in `Float32`, `Float64` in `Float64`, and
    /// `Decimal` in `Decimal`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidQuery`] for non-numeric inputs or [`Error::NumericOverflow`] on
    /// overflow.
    #[allow(clippy::cast_precision_loss)]
    pub fn sum_accum(acc: Option<Value>, val: &Value) -> Result<Value> {
        let err = |msg: String| Error::InvalidQuery { message: msg };
        match (acc, val) {
            (None, v) if v.as_i64().is_some() => Ok(Value::Int64(v.as_i64().expect("int"))),
            (Some(Value::Int64(a)), v) if v.as_i64().is_some() => {
                let x = v.as_i64().expect("int");
                match a.checked_add(x) {
                    Some(sum) => Ok(Value::Int64(sum)),
                    None => Decimal::new(i128::from(a) + i128::from(x), 0)
                        .map(Value::Decimal)
                        .map_err(|_| Error::NumericOverflow),
                }
            }
            (None, Value::Float32(f)) => Ok(Value::float32(f.get())),
            (Some(Value::Float32(a)), Value::Float32(f)) => Ok(Value::float32(a.get() + f.get())),
            (None, Value::Float64(f)) => Ok(Value::float(f.get())),
            (Some(Value::Float64(a)), Value::Float64(f)) => Ok(Value::float(a.get() + f.get())),
            (None, Value::Decimal(d)) => Ok(Value::Decimal(*d)),
            (Some(Value::Decimal(a)), Value::Decimal(b)) => {
                a.checked_add_mixed(*b).map(Value::Decimal)
            }
            (Some(Value::Decimal(a)), v) if v.as_i64().is_some() => {
                let b = v.as_i64().expect("int");
                Decimal::new(i128::from(b), 0)
                    .map_err(|_| Error::NumericOverflow)
                    .and_then(|bd| a.checked_add_mixed(bd))
                    .map(Value::Decimal)
            }
            (Some(Value::Int64(a)), Value::Decimal(b)) => Decimal::new(i128::from(a), 0)
                .map_err(|_| Error::NumericOverflow)
                .and_then(|ad| ad.checked_add_mixed(*b))
                .map(Value::Decimal),
            (Some(a), b) if a.as_numeric_f64().is_some() && b.as_numeric_f64().is_some() => {
                Ok(Value::float(
                    a.as_numeric_f64().expect("numeric") + b.as_numeric_f64().expect("numeric"),
                ))
            }
            (_, other) => Err(err(format!(
                "SUM requires numeric expression, found {other:?}"
            ))),
        }
    }

    /// Converts a numeric [`Value`] to `f64` for `AVG` and float arithmetic.
    #[allow(clippy::cast_precision_loss)]
    pub fn as_numeric_f64(&self) -> Option<f64> {
        match self {
            Value::Int16(x) => Some(f64::from(*x)),
            Value::Int32(x) => Some(f64::from(*x)),
            Value::Int64(x) => Some(*x as f64),
            Value::Float32(f) => Some(f64::from(f.get())),
            Value::Float64(f) => Some(f.get()),
            Value::Decimal(d) => Some(d.to_f64()),
            _ => None,
        }
    }

    /// Formats a numeric [`Value`] as a JSON number literal, keeping `Decimal` dispatch inside
    /// `types.rs` (ADR-0026).
    pub fn format_json_number(&self) -> Option<String> {
        match self {
            Value::Int16(n) => Some(n.to_string()),
            Value::Int32(n) => Some(n.to_string()),
            Value::Int64(n) => Some(n.to_string()),
            Value::Float32(f) if f.get().is_finite() => Some(f.get().to_string()),
            Value::Float64(f) if f.get().is_finite() => Some(f.get().to_string()),
            Value::Decimal(d) => Some(d.to_string()),
            _ => None,
        }
    }

    /// Negates a `Decimal` value if `self` is `Value::Decimal`, else returns `None`.
    pub fn try_neg_decimal(&self) -> Option<Result<Value>> {
        match self {
            Value::Decimal(d) => Some(
                d.units()
                    .checked_neg()
                    .and_then(|u| Decimal::new(u, d.scale()).ok())
                    .map(Value::Decimal)
                    .ok_or_else(|| Error::InvalidQuery {
                        message: "decimal negation overflow".to_owned(),
                    }),
            ),
            _ => None,
        }
    }

    /// Absolute value of a `Decimal` value if `self` is `Value::Decimal`, else returns `None`.
    pub fn try_abs_decimal(&self) -> Option<Result<Value>> {
        match self {
            Value::Decimal(d) => Some(
                d.units()
                    .checked_abs()
                    .and_then(|u| Decimal::new(u, d.scale()).ok())
                    .map(Value::Decimal)
                    .ok_or_else(|| Error::InvalidQuery {
                        message: "decimal ABS overflow".to_owned(),
                    }),
            ),
            _ => None,
        }
    }

    /// The date value `y-m-d`.
    ///
    /// # Errors
    ///
    /// `InvalidValue` for a date that does not exist or is out of range.
    pub fn date_ymd(y: i32, m: u32, d: u32) -> Result<Value> {
        Date::from_ymd(y, m, d).map(Value::Date)
    }

    /// The date value `days` after 1970-01-01.
    ///
    /// # Errors
    ///
    /// `InvalidValue` out of range.
    pub fn date_days(days: i32) -> Result<Value> {
        Date::from_days(days).map(Value::Date)
    }

    /// The timestamp value `us` microseconds after 1970-01-01T00:00:00.
    ///
    /// # Errors
    ///
    /// `InvalidValue` out of range.
    pub fn timestamp_micros(us: i64) -> Result<Value> {
        TimestampMicros::from_micros(us).map(Value::Timestamp)
    }

    /// Creates a `TIMESTAMPTZ` value from UTC microseconds since epoch (`ADR-0104`).
    pub fn timestamptz_micros(us: i64) -> Result<Value> {
        TimestampMicros::from_micros(us).map(Value::Timestamptz)
    }
}

fn eval_i32_op(op: NumericOp, a: i32, b: i32) -> Result<Value> {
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

fn round_int(n: i64, digits: i64) -> Result<i64> {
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
/// average's) need the room, so an average never overflows (`ADR-0026`).
fn avg_scale(precision: u8, scale: u8) -> u8 {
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

/// Accumulator for SQL `AVG(...)` over arbitrary expressions (`ADR-0026`).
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
}

impl AvgAcc {
    /// Accumulates a non-null numeric [`Value`] into this `AVG` accumulator.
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
                        message: format!("AVG requires numeric expression, found {other:?}"),
                    });
                };
                *sum += f;
                *count += 1;
                Ok(())
            }
            (_, other) => Err(Error::InvalidQuery {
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
                | Self::Float { count, .. } => {
                    *count = count.checked_add(extra).ok_or(Error::NumericOverflow)?;
                }
            }
        }
        Ok(())
    }

    /// Finalizes the accumulated `AVG` into a [`Value`] (`Value::Null` if empty), a decimal
    /// average at the scale `AVG` of `input` states ([`DataType::avg_type`]); without the input
    /// type, as for a `Decimal(38, s)` input.
    #[allow(clippy::cast_precision_loss)]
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
        }
    }
}

/// A decimal operation, at `scale` fractional digits when the operation's static type states one.
fn eval_decimal_op(op: NumericOp, a: Decimal, b: Decimal, scale: Option<u8>) -> Result<Value> {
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

fn canonical_dec_to_f64(d: Decimal) -> f64 {
    d.to_f64()
}

fn cmp_i64_f64(i: i64, f: f64) -> Option<std::cmp::Ordering> {
    if f.is_nan() {
        return Some(std::cmp::Ordering::Less);
    }
    // `-2^63` and `+2^63` are both exact in IEEE-754 f64.
    const MIN_F: f64 = -9_223_372_036_854_775_808.0;
    const MAX_EXCL_F: f64 = 9_223_372_036_854_775_808.0;
    if f < MIN_F {
        return Some(std::cmp::Ordering::Greater);
    }
    if f >= MAX_EXCL_F {
        return Some(std::cmp::Ordering::Less);
    }
    #[allow(clippy::cast_possible_truncation)]
    let trunc = f.trunc() as i64;
    let ord = i.cmp(&trunc);
    if ord != std::cmp::Ordering::Equal {
        return Some(ord);
    }
    let frac = f.fract();
    if frac == 0.0 {
        Some(std::cmp::Ordering::Equal)
    } else if frac > 0.0 {
        Some(std::cmp::Ordering::Less)
    } else {
        Some(std::cmp::Ordering::Greater)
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

fn u384_cmp(a: &[u64; 6], b: &[u64; 6]) -> std::cmp::Ordering {
    for i in (0..6).rev() {
        let ord = a[i].cmp(&b[i]);
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    std::cmp::Ordering::Equal
}

/// Exact mathematical comparison between a 38-digit [`Decimal`] (`u / 10^s`) and an IEEE-754
/// `f64` (`k * 2^p`), with `NaN` ordered greatest (matching [`cmp_i64_f64`] and [`F64::cmp`]).
fn cmp_decimal_f64(d: Decimal, f: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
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

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn dec(p: u8, s: u8) -> DataType {
        DataType::decimal(p, s).unwrap()
    }

    #[test]
    fn decimal_type_bounds() {
        assert!(matches!(
            DataType::decimal(0, 0),
            Err(Error::InvalidParameterValue { .. })
        ));
        assert!(matches!(
            DataType::decimal(39, 0),
            Err(Error::InvalidParameterValue { .. })
        ));
        assert!(matches!(
            DataType::decimal(4, 5),
            Err(Error::InvalidParameterValue { .. })
        ));
        assert_eq!(
            dec(18, 18),
            DataType::Decimal {
                precision: 18,
                scale: 18
            }
        );
        assert_eq!(dec(18, 18).physical(), PhysicalType::I64);
        assert_eq!(dec(19, 0).physical(), PhysicalType::I128);
        assert_eq!(dec(38, 38).physical(), PhysicalType::I128);
        assert!(
            !DataType::Decimal {
                precision: 3,
                scale: 4
            }
            .is_valid()
        );
        assert!(
            !DataType::Decimal {
                precision: 39,
                scale: 0
            }
            .is_valid()
        );
        assert_eq!(std::mem::size_of::<Decimal>(), 17);
        assert_eq!(std::mem::size_of::<Value>(), 24);
        assert!(DataType::Date.is_valid() && dec(1, 0).is_valid() && dec(38, 10).is_valid());
    }

    /// A decimal of a scale above 38 (which only `Value::from_physical` builds, unchecked in
    /// release, for a hand-built invalid type) displays instead of indexing `POW10` out of bounds;
    /// its integer part is 0, as every `i128` is below `10^39`. In a release build the value is
    /// read back through `from_physical` too (a debug build refuses it there).
    #[test]
    fn a_decimal_of_a_scale_above_38_displays() {
        let at = |units: i128, scale| Decimal::from_raw(scale, units).to_string();
        assert_eq!(at(5, 39), format!("0.{}5", "0".repeat(38)));
        assert_eq!(at(-5, 39), format!("-0.{}5", "0".repeat(38)));
        assert_eq!(
            at(i128::MIN, 39),
            "-0.170141183460469231731687303715884105728"
        );
        assert_eq!(at(0, 40), format!("0.{}", "0".repeat(40)));
        assert_eq!(at(7, 255), format!("0.{}7", "0".repeat(254)));
        // Valid scales are unchanged.
        assert_eq!(at(-123_456, 3), "-123.456");
        assert_eq!(at(i128::from(MAX_NARROW_UNITS), 18), "0.999999999999999999");
        assert_eq!(at(MAX_UNITS, 38), format!("0.{}", "9".repeat(38)));
        if !cfg!(debug_assertions) {
            let t = DataType::Decimal {
                precision: 39,
                scale: 39,
            };
            let Value::Decimal(d) = Value::from_physical(t, Physical::I128(5)) else {
                panic!("not a decimal")
            };
            assert_eq!(d.to_string(), format!("0.{}5", "0".repeat(38)));
        }
    }

    /// A `Decimal` type built by hand outside `1 ≤ p ≤ 38`, `s ≤ p` (the variant's fields are
    /// public) admits no value and has no integer range, and the public functions over it return
    /// their errors instead of indexing `POW10` out of bounds.
    #[test]
    fn an_invalid_decimal_type_panics_nowhere() {
        use crate::{Bands, Column, ColumnId, Key, ValueRange};
        use std::ops::Bound;
        let invalid = |precision, scale| DataType::Decimal { precision, scale };
        // The `f64` path of an invalid scale.
        assert!((invalid(39, 39).avg_finish(10, 2) - 5e-39).abs() < 1e-53);
        for t in [
            invalid(39, 0),
            invalid(255, 255),
            invalid(0, 0),
            invalid(4, 5),
        ] {
            let DataType::Decimal { scale, .. } = t else {
                unreachable!()
            };
            let v = Value::decimal(0, scale.min(MAX_DECIMAL_PRECISION)).unwrap();
            assert!(!t.is_valid() && !t.admits(&v), "{t:?}");
            assert_eq!(t.i64_range(), None, "{t:?}");
            assert_eq!(t.i128_range(), None, "{t:?}");
            assert_eq!(Value::try_from_physical(t, Physical::I64(0)), None);
            assert_eq!(Value::try_from_physical(t, Physical::I128(0)), None);
            assert!(matches!(
                Key::encode_typed(&[t], std::slice::from_ref(&v)),
                Err(Error::TypeMismatch { .. })
            ));
            assert!(Bands::new(t, vec![v.clone()]).is_err(), "{t:?}");
            let range = ValueRange {
                column: ColumnId::ZERO,
                lower: Bound::Included(v.clone()),
                upper: Bound::Unbounded,
            };
            assert!(range.validate(t).is_err(), "{t:?}");
            assert_eq!(range.i64_bounds(t), None, "{t:?}");
            assert_eq!(range.i128_bounds(t), None, "{t:?}");
            assert!(t.avg_finish(10, 2).is_finite(), "{t:?}");
            // `Column::push` keeps its documented debug check of the value against the type.
            let mut column = Column::empty(t);
            column.push(&Value::Null);
            let push = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| column.push(&v)));
            if cfg!(debug_assertions) {
                let message = push.unwrap_err();
                let message = message.downcast_ref::<String>().unwrap();
                assert!(message.contains("is not a Decimal"), "{message}");
            } else {
                assert!(push.is_ok());
            }
        }
    }

    #[test]
    fn admits_boundaries() {
        let t = dec(4, 2);
        assert!(t.admits(&Value::decimal(9_999, 2).unwrap()));
        assert!(t.admits(&Value::decimal(-9_999, 2).unwrap()));
        assert!(!t.admits(&Value::decimal(10_000, 2).unwrap()));
        assert!(!t.admits(&Value::decimal(-10_000, 2).unwrap()));
        assert!(!t.admits(&Value::decimal(1, 3).unwrap()), "scale mismatch");
        assert!(!t.admits(&Value::Int64(1)));
        assert!(!t.admits(&Value::Null));
        let narrow_max = i128::from(MAX_NARROW_UNITS);
        assert!(dec(18, 0).admits(&Value::decimal(narrow_max, 0).unwrap()));
        assert!(!dec(18, 0).admits(&Value::decimal(narrow_max + 1, 0).unwrap()));
        assert!(dec(19, 0).admits(&Value::decimal(narrow_max + 1, 0).unwrap()));
        let max = MAX_UNITS;
        assert!(dec(38, 0).admits(&Value::decimal(max, 0).unwrap()));
        assert!(dec(38, 0).admits(&Value::decimal(-max, 0).unwrap()));
        assert!(Value::decimal(max + 1, 0).is_err());
        assert!(Value::decimal(-max - 1, 0).is_err());
        assert!(Value::decimal(0, 39).is_err());
        assert!(DataType::Date.admits(&Value::Date(Date::MIN)));
        assert!(DataType::Date.admits(&Value::Date(Date::MAX)));
        assert!(Value::date_days(Date::MIN.days() - 1).is_err());
        assert!(Value::date_days(Date::MAX.days() + 1).is_err());
        assert!(Value::timestamp_micros(TimestampMicros::MIN.micros() - 1).is_err());
        assert!(Value::timestamp_micros(TimestampMicros::MAX.micros() + 1).is_err());
        assert!(DataType::Timestamp.admits(&Value::Timestamp(TimestampMicros::MAX)));
        assert!(!DataType::Timestamp.admits(&Value::Date(Date::MAX)));
        assert!(!DataType::Int64.admits(&Value::Date(Date::MAX)));
    }

    #[test]
    fn known_dates() {
        for (y, m, d, days) in [
            (1970, 1, 1, 0),
            (1969, 12, 31, -1),
            (2000, 2, 29, 11_016),
            (2000, 3, 1, 11_017),
            (1900, 3, 1, -25_508),
            (2024, 10, 4, 20_000),
            (1, 1, 1, -719_162),
            (9999, 12, 31, 2_932_896),
        ] {
            let date = Date::from_ymd(y, m, d).unwrap();
            assert_eq!(date.days(), days, "{y}-{m}-{d}");
            assert_eq!(date.ymd(), (y, m, d));
        }
        assert!(
            Date::from_ymd(1900, 2, 29).is_err(),
            "1900 is not a leap year"
        );
        assert!(Date::from_ymd(2023, 2, 29).is_err());
        assert!(Date::from_ymd(2024, 2, 29).is_ok());
        assert!(Date::from_ymd(2024, 4, 31).is_err());
        assert!(Date::from_ymd(0, 12, 31).is_err());
        assert!(Date::from_ymd(10_000, 1, 1).is_err());
        assert!(Date::from_ymd(2024, 13, 1).is_err());
        assert!(Date::from_ymd(2024, 1, 0).is_err());
    }

    #[test]
    fn display_and_parse() {
        for (text, scale, units) in [
            ("12.50", 2, 1_250i128),
            ("-12.50", 2, -1_250),
            ("0.05", 2, 5),
            ("-0.05", 2, -5),
            ("7", 0, 7),
            ("0.000000000000000001", 18, 1),
            (
                "12345678901234567890.12345",
                5,
                1_234_567_890_123_456_789_012_345,
            ),
            (
                "-1234567890123456789012345678.0123456789",
                10,
                -12_345_678_901_234_567_890_123_456_780_123_456_789,
            ),
            ("0.00000000000000000000000000000000000001", 38, 1),
        ] {
            let d = Decimal::parse(text, scale).unwrap();
            assert_eq!((d.units(), d.scale()), (units, scale));
            assert_eq!(d.to_string(), text);
        }
        assert_eq!(Decimal::parse("12.5", 2).unwrap().units(), 1_250);
        assert_eq!(Decimal::parse("+3", 1).unwrap().units(), 30);
        assert_eq!(Decimal::parse(".5", 1).unwrap().units(), 5);
        assert_eq!(Decimal::parse("1e3", 2).unwrap().units(), 100_000);
        for bad in [
            "", "-", ".", "1.", "1.234", "1e", "1e+a", "--1", " 1", "1,5",
        ] {
            assert!(Decimal::parse(bad, 2).is_err(), "{bad:?}");
        }
        // 19 digits succeeds now; 39 digits fails.
        assert_eq!(
            Decimal::parse("1000000000000000000", 0).unwrap().units(),
            1_000_000_000_000_000_000
        );
        assert!(
            Decimal::parse(&format!("1{}", "0".repeat(38)), 0).is_err(),
            "39 digits"
        );
        assert_eq!(dec(4, 2).parse_value("12.50"), Value::decimal(1_250, 2));
        assert!(
            dec(3, 2).parse_value("12.50").is_err(),
            "above the precision"
        );
        assert_eq!(
            dec(25, 5).parse_value("12345678901234567890.12345"),
            Value::decimal(1_234_567_890_123_456_789_012_345, 5)
        );
        assert_eq!(
            DataType::Date.parse_value("2024-10-04"),
            Value::date_days(20_000)
        );
        let ts = DataType::Timestamp
            .parse_value("2024-10-04T12:00:00.000001")
            .unwrap();
        assert_eq!(
            ts,
            Value::timestamp_micros(20_000 * MICROS_PER_DAY + 12 * 3_600_000_000 + 1).unwrap()
        );
        let Value::Timestamp(t) = ts else { panic!() };
        assert_eq!(t.to_string(), "2024-10-04T12:00:00.000001");
        assert_eq!(
            TimestampMicros::parse("2024-10-04T12:00:00.5")
                .unwrap()
                .micros()
                % 1_000_000,
            500_000
        );
        assert_eq!(TimestampMicros::MIN.to_string(), "0001-01-01T00:00:00");
        assert_eq!(
            TimestampMicros::MAX.to_string(),
            "9999-12-31T23:59:59.999999"
        );
        assert_eq!(Date::MIN.to_string(), "0001-01-01");
        assert_eq!(
            TimestampMicros::parse("2024-10-04 12:00:00").unwrap(),
            TimestampMicros::parse("2024-10-04T12:00:00").unwrap()
        );
        assert_eq!(
            TimestampMicros::parse("2024-10-04T12:00:00.5Z").unwrap(),
            TimestampMicros::parse("2024-10-04T12:00:00.5").unwrap()
        );
        assert_eq!(
            TimestampMicros::parse("2024-10-04 12:00:00+00:00").unwrap(),
            TimestampMicros::parse("2024-10-04T12:00:00").unwrap()
        );
        assert_eq!(
            TimestampMicros::parse("2024-10-04 12:00:00+00").unwrap(),
            TimestampMicros::parse("2024-10-04T12:00:00").unwrap()
        );
        for bad in [
            "2024-10-04",
            "2024-10-04T24:00:00",
            "2024-10-04T12:60:00",
            "2024-10-04T12:00:00.",
            "2024-10-04T12:00:00.1234567",
            "2024-10-04T12:00:00+02:00",
            "2024-10-04X12:00:00",
        ] {
            assert!(TimestampMicros::parse(bad).is_err(), "{bad:?}");
        }
        for bad in ["2024-1-04", "2024/10/04", "+024-10-04", "2024-10-4x"] {
            assert!(Date::parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(DataType::Int64.parse_value("-3"), Ok(Value::Int64(-3)));
        assert_eq!(DataType::Bool.parse_value("true"), Ok(Value::Bool(true)));
        assert!(DataType::Bool.parse_value("yes").is_err());
        assert_eq!(DataType::Text.parse_value("x"), Ok(Value::text("x")));
    }

    #[test]
    fn predicates_and_comparability() {
        let all = [
            DataType::Int64,
            DataType::Float64,
            DataType::Bool,
            DataType::Text,
            DataType::Json,
            dec(12, 2),
            dec(25, 5),
            DataType::Date,
            DataType::Timestamp,
        ];
        let keys: Vec<_> = all.iter().filter(|t| t.is_key_type()).collect();
        assert_eq!(keys.len(), 7);
        assert!(all.iter().all(|t| t.is_key_type() == t.is_index_type()));
        assert_eq!(all.iter().filter(|t| t.is_orderable()).count(), 8);
        assert!(DataType::comparable(dec(12, 2), dec(14, 2)));
        assert!(DataType::comparable(dec(12, 2), dec(25, 2)));
        assert!(!DataType::comparable(dec(12, 2), dec(12, 3)));
        assert!(DataType::comparable(
            dec(12, 2),
            DataType::of_literal(&Value::decimal(5, 2).unwrap()).unwrap()
        ));
        assert!(!DataType::comparable(DataType::Date, DataType::Timestamp));
        assert!(!DataType::comparable(DataType::Int64, DataType::Date));
        assert_eq!(DataType::of_literal(&Value::Null), None);
        assert_eq!(
            DataType::of_literal(&Value::Int64(1)),
            Some(DataType::Int64)
        );
        assert_eq!(
            DataType::of_literal(&Value::decimal(1_234_567_890_123_456_789_012_345, 5).unwrap()),
            Some(dec(38, 5))
        );
        for t in all {
            match t {
                DataType::Decimal { precision, .. } if precision > MAX_NARROW_DECIMAL_PRECISION => {
                    assert_eq!(t.physical(), PhysicalType::I128);
                }
                DataType::Int64
                | DataType::Decimal { .. }
                | DataType::Date
                | DataType::Timestamp => assert_eq!(t.physical(), PhysicalType::I64),
                _ => assert!(!matches!(
                    t.physical(),
                    PhysicalType::I64 | PhysicalType::I128
                )),
            }
        }
    }

    #[test]
    fn aggregate_types_and_finishers() {
        assert_eq!(dec(4, 2).sum_type(), Some(dec(18, 2)));
        assert_eq!(dec(25, 5).sum_type(), Some(dec(38, 5)));
        assert_eq!(dec(4, 2).avg_type(), Some(dec(38, 16)));
        assert_eq!(dec(30, 2).avg_type(), Some(dec(38, 10)));
        assert_eq!(dec(38, 20).avg_type(), Some(dec(38, 20)));
        assert_eq!(dec(25, 5).avg_type(), Some(dec(38, 16)));
        assert_eq!(DataType::Date.sum_type(), None);
        assert_eq!(DataType::Timestamp.avg_type(), None);
        assert_eq!(DataType::Int64.sum_type(), Some(DataType::Int64));
        assert_eq!(DataType::Text.avg_type(), None);
        assert_eq!(
            dec(4, 2).sum_finish(1_250),
            Ok(Value::decimal(1_250, 2).unwrap())
        );
        assert_eq!(
            dec(4, 2).sum_finish(i128::from(MAX_NARROW_UNITS) + 1),
            Err(Error::NumericOverflow)
        );
        assert_eq!(
            dec(25, 5).sum_finish(MAX_UNITS),
            Ok(Value::decimal(MAX_UNITS, 5).unwrap())
        );
        assert_eq!(
            dec(25, 5).sum_finish(MAX_UNITS + 1),
            Err(Error::NumericOverflow)
        );
        assert_eq!(
            DataType::Int64.sum_finish(i128::from(i64::MAX) + 1),
            Err(Error::NumericOverflow)
        );
        assert_eq!(DataType::Int64.sum_finish(-3), Ok(Value::Int64(-3)));
        assert!((dec(4, 2).avg_finish(1_000, 4) - 2.5).abs() < 1e-12);
        assert!((dec(38, 38).avg_finish(POW10[38] - 1, 2) - 0.5).abs() < 1e-12);
        assert!((DataType::Int64.avg_finish(7, 2) - 3.5).abs() < 1e-12);
        let avg_col = dec(38, 2)
            .avg_finish_column_i192([(900_719_925_474_099_301_u128, 0, 1, true)])
            .unwrap();
        assert_eq!(
            avg_col.get(0).format_text().as_deref(),
            Some("9007199254740993.01")
        );
        // A narrower input: `max(s, 16)` places, whatever the values.
        let avg_col = dec(18, 2)
            .avg_finish_column_i128([(1_000, 3), (900, 1)])
            .unwrap();
        assert_eq!(avg_col.data_type(), dec(38, 16));
        assert_eq!(
            avg_col.get(0).format_text().as_deref(),
            Some("3.3333333333333333")
        );
        assert_eq!(
            avg_col.get(1).format_text().as_deref(),
            Some("9.0000000000000000")
        );
        let mut avg_acc = AvgAcc::default();
        avg_acc
            .push(&Value::Decimal(
                Decimal::parse("9007199254740993.01", 2).unwrap(),
            ))
            .unwrap();
        assert_eq!(
            avg_acc
                .finish(Some(dec(18, 2)))
                .unwrap()
                .format_text()
                .as_deref(),
            Some("9007199254740993.0100000000000000")
        );
        let a = Decimal::new(5, 2).unwrap();
        assert_eq!(a.checked_add(a), Decimal::new(10, 2).ok());
        assert_eq!(a.checked_add(Decimal::new(5, 1).unwrap()), None);
        let max = Decimal::new(MAX_UNITS, 2).unwrap();
        assert_eq!(max.checked_add(a), None);
    }

    fn typed_value() -> impl Strategy<Value = (DataType, Value)> {
        prop_oneof![
            (1u8..=38, 0u8..=38, any::<i128>()).prop_map(|(p, s, u)| {
                let s = s.min(p);
                let t = dec(p, s);
                let units = u % POW10[usize::from(p)];
                (t, Value::decimal(units, s).unwrap())
            }),
            (Date::MIN.days()..=Date::MAX.days())
                .prop_map(|d| (DataType::Date, Value::date_days(d).unwrap())),
            (TimestampMicros::MIN.micros()..=TimestampMicros::MAX.micros())
                .prop_map(|t| (DataType::Timestamp, Value::timestamp_micros(t).unwrap())),
            any::<i64>().prop_map(|n| (DataType::Int64, Value::Int64(n))),
            any::<bool>().prop_map(|b| (DataType::Bool, Value::Bool(b))),
            "[a-z]{0,4}".prop_map(|s| (DataType::Text, Value::text(&s))),
        ]
    }

    fn text_of(v: &Value) -> String {
        match v {
            Value::Decimal(d) => d.to_string(),
            Value::Date(d) => d.to_string(),
            Value::Timestamp(t) => t.to_string(),
            Value::Int64(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Text(s) => s.to_string(),
            other => panic!("{other:?}"),
        }
    }

    /// The limits of `try_from_physical`.
    #[test]
    fn try_from_physical_limits() {
        let d = dec(3, 1);
        let i = Physical::I64;
        assert_eq!(
            Value::try_from_physical(d, i(999)),
            Value::decimal(999, 1).ok()
        );
        assert_eq!(Value::try_from_physical(d, i(-1000)), None);
        assert_eq!(Value::try_from_physical(d, Physical::I128(999)), None);
        let wide = dec(25, 5);
        assert_eq!(
            Value::try_from_physical(wide, Physical::I128(1_234_567_890_123_456_789_012_345)),
            Value::decimal(1_234_567_890_123_456_789_012_345, 5).ok()
        );
        assert_eq!(
            Value::try_from_physical(wide, Physical::I128(POW10[25])),
            None
        );
        assert_eq!(Value::try_from_physical(wide, i(0)), None);
        let (lo, hi) = (i64::from(Date::MIN.days()), i64::from(Date::MAX.days()));
        assert!(Value::try_from_physical(DataType::Date, i(lo)).is_some());
        assert!(Value::try_from_physical(DataType::Date, i(hi)).is_some());
        assert_eq!(Value::try_from_physical(DataType::Date, i(lo - 1)), None);
        assert_eq!(Value::try_from_physical(DataType::Date, i(hi + 1)), None);
        let (lo, hi) = (TimestampMicros::MIN.micros(), TimestampMicros::MAX.micros());
        assert!(Value::try_from_physical(DataType::Timestamp, i(hi)).is_some());
        assert_eq!(
            Value::try_from_physical(DataType::Timestamp, i(hi + 1)),
            None
        );
        assert_eq!(
            Value::try_from_physical(DataType::Timestamp, i(lo - 1)),
            None
        );
        assert_eq!(
            Value::try_from_physical(DataType::Int64, i(i64::MIN)),
            Some(Value::Int64(i64::MIN))
        );
        assert_eq!(Value::try_from_physical(DataType::Bool, i(1)), None);
        assert_eq!(
            Value::try_from_physical(DataType::Text, Physical::Text("a")),
            Some(Value::text("a"))
        );
        assert_eq!(
            Value::try_from_physical(DataType::Date, Physical::Null),
            Some(Value::Null)
        );
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        #[test]
        fn physical_round_trip((t, v) in typed_value()) {
            prop_assert!(t.admits(&v));
            let p = v.physical_for(t);
            prop_assert_eq!(Value::from_physical(t, p), v.clone());
            prop_assert_eq!(Value::try_from_physical(t, p), Some(v.clone()));
            prop_assert_eq!(t.parse_value(&text_of(&v)), Ok(v));
        }

        /// `try_from_physical` admits exactly the integers that are values of the type (the
        /// storage decoders' check).
        #[test]
        fn try_from_physical_checks_the_range((t, _) in typed_value(), n in any::<i64>(), w in any::<i128>()) {
            let got64 = Value::try_from_physical(t, Physical::I64(n));
            if t.physical() == PhysicalType::I64 {
                prop_assert_eq!(got64.as_ref().is_some_and(|v| t.admits(v)), got64.is_some());
                prop_assert!(got64.is_none_or(|v| v.physical_for(t) == Physical::I64(n)));
            } else {
                prop_assert_eq!(got64, None);
            }
            let got128 = Value::try_from_physical(t, Physical::I128(w));
            if t.physical() == PhysicalType::I128 {
                prop_assert_eq!(got128.as_ref().is_some_and(|v| t.admits(v)), got128.is_some());
                prop_assert!(got128.is_none_or(|v| v.physical_for(t) == Physical::I128(w)));
            } else {
                prop_assert_eq!(got128, None);
            }
        }

        /// Within one type the internal order is the numeric (physical) order.
        #[test]
        fn order_is_numeric((t, a) in typed_value(), b in any::<i128>()) {
            let b = match (t, &a) {
                (DataType::Decimal { precision, scale }, _) => {
                    Value::decimal(b % POW10[usize::from(precision)], scale).unwrap()
                }
                (DataType::Date, _) => Value::date_days(
                    i32::try_from(
                        b.rem_euclid(i128::from(Date::MAX.days() - Date::MIN.days())),
                    )
                    .unwrap()
                        + Date::MIN.days(),
                )
                .unwrap(),
                (DataType::Timestamp, _) => Value::timestamp_micros(
                    i64::try_from(b.rem_euclid(i128::from(TimestampMicros::MAX.micros()))).unwrap(),
                )
                .unwrap(),
                _ => return Ok(()),
            };
            match (a.physical_for(t), b.physical_for(t)) {
                (Physical::I64(x), Physical::I64(y)) => prop_assert_eq!(a.cmp(&b), x.cmp(&y)),
                (Physical::I128(x), Physical::I128(y)) => prop_assert_eq!(a.cmp(&b), x.cmp(&y)),
                other => panic!("unexpected physical pair: {other:?}"),
            }
            prop_assert!(a.same_type(&b));
        }

        #[test]
        fn date_civil_round_trip(days in Date::MIN.days()..=Date::MAX.days()) {
            let d = Date::from_days(days).unwrap();
            let (y, m, dd) = d.ymd();
            prop_assert_eq!(Date::from_ymd(y, m, dd), Ok(d));
            prop_assert_eq!(Date::parse(&d.to_string()), Ok(d));
        }

        /// Exact 256-bit multiply-then-divide identity: `(a * b + r) / b == a` with remainder `r`.
        #[test]
        fn u256_mul_div_round_trip(a in any::<u128>(), b in 1u128..=u128::MAX, r_raw in any::<u128>()) {
            let r = r_raw % b;
            let prod = mul_u128_wide(a, b);
            let sum = u256_add(prod, (0, r));
            let (q_hi, q_lo, rem) = div_rem_u256_by_u128(sum.0, sum.1, b);
            prop_assert_eq!(q_hi, 0);
            prop_assert_eq!(q_lo, a);
            prop_assert_eq!(rem, r);
        }
    }

    #[test]
    fn decimal_arithmetic_and_rounding() {
        let d = |s: &str, sc: u8| Decimal::parse(s, sc).unwrap();
        assert_eq!(
            d("12.50", 2)
                .checked_add_mixed(d("0.125", 3))
                .unwrap()
                .to_string(),
            "12.625"
        );
        assert_eq!(
            d("12.50", 2)
                .checked_sub_mixed(d("20.0", 1))
                .unwrap()
                .to_string(),
            "-7.50"
        );
        assert_eq!(
            d("0.10", 2)
                .checked_mul_mixed(d("0.20", 2))
                .unwrap()
                .to_string(),
            "0.0200"
        );
        // Scale sum 20 <= 38 is exact; scale sum > 38 rounds half away from zero to 38 digits.
        assert_eq!(
            d("0.1234567890", 10)
                .checked_mul_mixed(d("0.1234567890", 10))
                .unwrap()
                .to_string(),
            "0.01524157875019052100"
        );
        assert_eq!(
            d("0.00000000000000000005", 20)
                .checked_mul_mixed(d("0.00000000000000000010", 20))
                .unwrap()
                .to_string(),
            "0.00000000000000000000000000000000000001"
        );
        // 25-digit and 38-digit exact arithmetic.
        assert_eq!(
            d("12345678901234567890.12345", 5)
                .checked_add_mixed(d("0.87655", 5))
                .unwrap()
                .to_string(),
            "12345678901234567891.00000"
        );
        assert_eq!(
            d("10000000000000000000", 0)
                .checked_mul_mixed(d("1000000000000000000", 0))
                .unwrap()
                .to_string(),
            "10000000000000000000000000000000000000"
        );
        // PG select_div_scale: large integer quotient keeps dividend scale (2).
        assert_eq!(
            d("100000000000000000000000000000.00", 2)
                .checked_div_mixed(d("4", 0))
                .unwrap()
                .to_string(),
            "25000000000000000000000000000.00"
        );
        // Exact cmp_mixed at 38-digit extremes without intermediate overflow.
        assert_eq!(
            d(&"9".repeat(38), 0).cmp_mixed(d(&format!("0.{}", "9".repeat(38)), 38)),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            d("12345678901234567890.12345", 5).cmp_mixed(d("12345678901234567890.1234500000", 10)),
            std::cmp::Ordering::Equal
        );
        // PG select_div_scale division scales: 10.00/3 -> scale 16, 2.00/3 -> scale 20.
        assert_eq!(
            d("10.00", 2)
                .checked_div_mixed(d("3", 0))
                .unwrap()
                .to_string(),
            "3.3333333333333333"
        );
        assert_eq!(
            d("2.00", 2)
                .checked_div_mixed(d("3", 0))
                .unwrap()
                .to_string(),
            "0.66666666666666666667"
        );
        assert_eq!(
            d("-2.00", 2)
                .checked_div_mixed(d("3", 0))
                .unwrap()
                .to_string(),
            "-0.66666666666666666667"
        );
        assert_eq!(
            d("1.00", 2)
                .checked_div_mixed(d("3", 0))
                .unwrap()
                .checked_mul_mixed(d("30000", 0))
                .unwrap()
                .round_to_scale(2)
                .unwrap()
                .to_string(),
            "10000.00"
        );
        // Assignment rounding half away from zero + 22003 overflow on integer carry.
        assert_eq!(
            Decimal::parse_rounded("1.005", 6, 2).unwrap().to_string(),
            "1.01"
        );
        assert_eq!(
            Decimal::parse_rounded("-1.005", 6, 2).unwrap().to_string(),
            "-1.01"
        );
        assert_eq!(
            Decimal::parse_rounded("0.005", 6, 2).unwrap().to_string(),
            "0.01"
        );
        assert_eq!(
            Decimal::parse_rounded("-0.005", 6, 2).unwrap().to_string(),
            "-0.01"
        );
        assert_eq!(
            Decimal::parse_rounded("1.004999999999999", 6, 2)
                .unwrap()
                .to_string(),
            "1.00"
        );
        assert_eq!(
            Decimal::parse_rounded("9.995", 3, 2),
            Err(Error::NumericOverflow)
        );
        assert_eq!(
            Decimal::parse_rounded("-9.995", 3, 2),
            Err(Error::NumericOverflow)
        );
        // Scientific-notation Decimal parsing (e.g. Python Decimal('1E-7'), Decimal('4E+8')).
        assert_eq!(
            Decimal::parse_untyped("1E-7").unwrap().to_string(),
            "0.0000001"
        );
        assert_eq!(
            Decimal::parse_untyped("6.96E-12").unwrap().to_string(),
            "0.00000000000696"
        );
        assert_eq!(
            Decimal::parse_untyped("4E+8").unwrap().to_string(),
            "400000000"
        );
        assert_eq!(
            Decimal::parse_untyped("-1.521E+15").unwrap().to_string(),
            "-1521000000000000"
        );
        assert_eq!(
            Decimal::parse_rounded("1E-500", 10, 2).unwrap().to_string(),
            "0.00"
        );
        assert_eq!(
            Decimal::parse_rounded("0E+999999", 10, 2)
                .unwrap()
                .to_string(),
            "0.00"
        );
        assert_eq!(
            Decimal::parse_rounded("1E+500", 38, 2),
            Err(Error::NumericOverflow)
        );
        assert!(Decimal::parse_untyped("1E").is_err());
        assert!(Decimal::parse_untyped("1E2E3").is_err());
        assert_eq!(
            d("10.50", 2)
                .checked_rem_mixed(d("3", 0))
                .unwrap()
                .to_string(),
            "1.50"
        );
        assert!(d("1", 0).checked_div_mixed(d("0", 0)).is_err());
        assert!(d("1", 0).checked_rem_mixed(d("0", 0)).is_err());
        assert!(matches!(
            Decimal::new(MAX_UNITS, 0)
                .unwrap()
                .checked_add_mixed(d("1", 0)),
            Err(Error::NumericOverflow)
        ));
        // ROUND half away from zero, FLOOR, CEIL.
        assert_eq!(d("2.50", 2).round(0).unwrap().to_string(), "3");
        assert_eq!(d("-2.50", 2).round(0).unwrap().to_string(), "-3");
        assert_eq!(d("123.456", 3).round(2).unwrap().to_string(), "123.46");
        assert_eq!(d("125.4", 1).round(-1).unwrap().to_string(), "130");
        assert_eq!(d("1.23", 2).round(i64::MIN).unwrap().to_string(), "0");
        assert_eq!(d("12.50", 2).floor().unwrap().to_string(), "12");
        assert_eq!(d("-12.50", 2).floor().unwrap().to_string(), "-13");
        assert_eq!(d("12.50", 2).ceil().unwrap().to_string(), "13");
        assert_eq!(d("-12.50", 2).ceil().unwrap().to_string(), "-12");
    }

    #[test]
    fn mixed_numeric_cmp_and_coercion() {
        use std::cmp::Ordering;
        // Exact i64 vs f64 near 2^53 and i64 extremes.
        assert_eq!(
            Value::Int64(9_007_199_254_740_993)
                .sql_cmp_mixed(&Value::float(9_007_199_254_740_992.0))
                .unwrap(),
            Some(Ordering::Greater)
        );
        assert_eq!(
            Value::Int64(1).sql_cmp_mixed(&Value::float(1.5)).unwrap(),
            Some(Ordering::Less)
        );
        assert_eq!(
            Value::Int64(-1).sql_cmp_mixed(&Value::float(-1.5)).unwrap(),
            Some(Ordering::Greater)
        );
        assert_eq!(
            Value::Int64(i64::MIN)
                .sql_cmp_mixed(&Value::float(i64::MIN as f64))
                .unwrap(),
            Some(Ordering::Equal)
        );
        assert_eq!(
            Value::Int64(i64::MAX)
                .sql_cmp_mixed(&Value::float(9_223_372_036_854_775_808.0))
                .unwrap(),
            Some(Ordering::Less)
        );
        // Exact i64 vs Decimal.
        assert_eq!(
            Value::Int64(10)
                .sql_cmp_mixed(&Value::decimal(1000, 2).unwrap())
                .unwrap(),
            Some(Ordering::Equal)
        );
        assert_eq!(
            Value::Int64(10)
                .sql_cmp_mixed(&Value::decimal(1001, 2).unwrap())
                .unwrap(),
            Some(Ordering::Less)
        );
        // Decimal vs Float64.
        assert_eq!(
            Value::decimal(1010, 2)
                .unwrap()
                .sql_cmp_mixed(&Value::float(10.1))
                .unwrap(),
            Some(Ordering::Equal)
        );
        // Numeric promotion lattice in common_type and coerce_to_type.
        assert_eq!(DataType::Int64.common_type(dec(10, 2)), Some(dec(38, 2)));
        assert!(Value::Int64(i64::MAX).coerce_to_type(dec(38, 2)).is_ok());
        assert_eq!(DataType::Int64.common_type(dec(25, 5)), Some(dec(38, 5)));
        assert_eq!(dec(18, 2).common_type(dec(18, 10)), Some(dec(38, 10)));
        assert_eq!(
            DataType::Int64.common_type(DataType::Float64),
            Some(DataType::Float64)
        );
        assert_eq!(
            dec(10, 2).common_type(DataType::Float64),
            Some(DataType::Float64)
        );
        assert_eq!(
            Value::Int64(42).coerce_to_type(dec(10, 2)).unwrap(),
            Value::decimal(4_200, 2).unwrap()
        );
        assert_eq!(
            Value::Int64(42).coerce_to_type(DataType::Float64).unwrap(),
            Value::float(42.0)
        );
        assert_eq!(
            Value::decimal(125, 2)
                .unwrap()
                .coerce_to_type(DataType::Float64)
                .unwrap(),
            Value::float(1.25)
        );
        // Lossless cmp literal coercion preserves pushdown for float_col > 0 and rejects int_col > 1.5.
        assert_eq!(
            Value::Int64(0).try_coerce_cmp_literal(DataType::Float64),
            Some(Value::float(0.0))
        );
        assert_eq!(
            Value::float(1.5).try_coerce_cmp_literal(DataType::Int64),
            None
        );
        assert_eq!(
            Value::float(2.0).try_coerce_cmp_literal(DataType::Int64),
            Some(Value::Int64(2))
        );
        assert_eq!(
            Value::Int64(9_007_199_254_740_993).try_coerce_cmp_literal(DataType::Float64),
            None
        );
    }

    #[test]
    fn date_trunc_and_extract_fields() {
        let ts = TimestampMicros::parse("2024-10-04 15:23:45.123456").unwrap();
        assert_eq!(
            ts.date_trunc("year").unwrap().to_string(),
            "2024-01-01T00:00:00"
        );
        assert_eq!(
            ts.date_trunc("quarter").unwrap().to_string(),
            "2024-10-01T00:00:00"
        );
        assert_eq!(
            ts.date_trunc("month").unwrap().to_string(),
            "2024-10-01T00:00:00"
        );
        // 2024-10-04 is Friday -> ISO week Monday is 2024-09-30.
        assert_eq!(
            ts.date_trunc("week").unwrap().to_string(),
            "2024-09-30T00:00:00"
        );
        assert_eq!(
            ts.date_trunc("hour").unwrap().to_string(),
            "2024-10-04T15:00:00"
        );
        assert_eq!(
            ts.date_trunc("minute").unwrap().to_string(),
            "2024-10-04T15:23:00"
        );
        assert_eq!(ts.extract_field("year").unwrap(), 2024.0);
        assert_eq!(ts.extract_field("quarter").unwrap(), 4.0);
        assert_eq!(ts.extract_field("month").unwrap(), 10.0);
        assert_eq!(ts.extract_field("day").unwrap(), 4.0);
        assert_eq!(ts.extract_field("dow").unwrap(), 5.0);
        assert_eq!(ts.extract_field("isodow").unwrap(), 5.0);
        assert_eq!(ts.extract_field("week").unwrap(), 40.0);
        assert_eq!(ts.extract_field("hour").unwrap(), 15.0);
        assert_eq!(ts.extract_field("minute").unwrap(), 23.0);
        assert!((ts.extract_field("second").unwrap() - 45.123456).abs() < 1e-9);
        assert!(ts.date_trunc("bogus").is_err());
        assert!(ts.extract_field("bogus").is_err());
    }

    #[test]
    fn decimal_parse_untyped_and_cmp_literal_coercion() {
        let d = Decimal::parse_untyped("90071992547409.92").unwrap();
        assert_eq!(d.units(), 9_007_199_254_740_992);
        assert_eq!(d.scale(), 2);

        let d_neg = Decimal::parse_untyped_signed("90071992547409.93", true).unwrap();
        assert_eq!(d_neg.units(), -9_007_199_254_740_993);
        assert_eq!(d_neg.scale(), 2);

        // Leading integer zeros and excess trailing fractional zeros trim losslessly to fit 38 digits.
        let lead = Decimal::parse_untyped(&format!("{}1.50", "0".repeat(40))).unwrap();
        assert_eq!(lead, Decimal::new(150, 2).unwrap());
        let trail = Decimal::parse_untyped(&format!(
            "123456789012345678901234567890.12{}",
            "0".repeat(12)
        ))
        .unwrap();
        assert_eq!(
            trail,
            Decimal::new(12_345_678_901_234_567_890_123_456_789_012_000_000, 8).unwrap()
        );

        // 38-digit positive and negative boundaries succeed; 39 significant digits fail cleanly.
        assert_eq!(
            Decimal::parse_untyped(&format!("{}.99", "9".repeat(36))).unwrap(),
            Decimal::new(MAX_UNITS, 2).unwrap()
        );
        assert_eq!(
            Decimal::parse_untyped(&format!("-{}.99", "9".repeat(36))).unwrap(),
            Decimal::new(-MAX_UNITS, 2).unwrap()
        );
        assert!(Decimal::parse_untyped(&format!("{}.991", "9".repeat(36))).is_err());
        assert!(Decimal::parse_untyped("10.").is_err());

        // Comparison literal coercion: exact Decimal rescaling, lossy returns None, Float64 promotes.
        let dec18_2 = DataType::decimal(18, 2).unwrap();
        assert_eq!(
            Value::decimal(15, 1)
                .unwrap()
                .try_coerce_cmp_literal(dec18_2),
            Some(Value::decimal(150, 2).unwrap())
        );
        assert_eq!(
            Value::decimal(90_071_992_547_409_925, 3)
                .unwrap()
                .try_coerce_cmp_literal(dec18_2),
            None
        );
        assert_eq!(
            Value::decimal(150, 2)
                .unwrap()
                .try_coerce_cmp_literal(DataType::Float64),
            Some(Value::float(1.5))
        );
        assert_eq!(
            Value::decimal(200, 2)
                .unwrap()
                .try_coerce_cmp_literal(DataType::Int64),
            Some(Value::Int64(2))
        );
        assert_eq!(
            Value::decimal(250, 2)
                .unwrap()
                .try_coerce_cmp_literal(DataType::Int64),
            None
        );
    }

    #[test]
    fn value_to_sql_literal_formats_all_types() {
        assert_eq!(Value::Null.to_sql_literal(), "NULL");
        assert_eq!(Value::Bool(true).to_sql_literal(), "TRUE");
        assert_eq!(Value::Bool(false).to_sql_literal(), "FALSE");
        assert_eq!(Value::Int64(42).to_sql_literal(), "42");
        assert_eq!(Value::Int64(-7).to_sql_literal(), "-7");
        assert_eq!(
            Value::Int64(i64::MIN).to_sql_literal(),
            "-9223372036854775808"
        );
        assert_eq!(Value::float(1.5).to_sql_literal(), "1.5e0");
        assert_eq!(Value::float(f64::NAN).to_sql_literal(), "'NaN'");
        assert_eq!(Value::float(f64::INFINITY).to_sql_literal(), "'inf'");
        assert_eq!(Value::float(f64::NEG_INFINITY).to_sql_literal(), "'-inf'");
        assert_eq!(Value::text("it's ok").to_sql_literal(), "'it''s ok'");
        assert_eq!(
            Value::Json(Json::parse("{\"a\":\"b'c\"}").unwrap()).to_sql_literal(),
            "'{\"a\":\"b''c\"}'"
        );
        assert_eq!(Value::decimal(-150, 2).unwrap().to_sql_literal(), "-1.50");
        assert_eq!(
            Value::Date(Date::parse("2026-12-11").unwrap()).to_sql_literal(),
            "'2026-12-11'"
        );
        assert_eq!(
            Value::Timestamp(TimestampMicros::parse("2026-12-11 01:02:03").unwrap())
                .to_sql_literal(),
            "'2026-12-11T01:02:03'"
        );
        assert_eq!(Value::bytes([0x0a, 0xff]).to_sql_literal(), "'\\x0aff'");
    }

    #[test]
    fn decimal_pg_binary_wire_roundtrip_and_golden_bytes() {
        // Golden PostgreSQL v3 binary NUMERIC encodings verified against PG 16:
        // 12345.67 -> ndigits=3, weight=1, sign=0x0000, dscale=2, digits=[1, 2345, 6700]
        let d = Decimal::parse("12345.67", 2).unwrap();
        let mut wire = Vec::new();
        d.write_pg_binary(&mut wire);
        assert_eq!(
            wire,
            [
                0, 3, // ndigits = 3
                0, 1, // weight = 1
                0, 0, // sign = POS
                0, 2, // dscale = 2
                0, 1, // 1 * 10000^1
                9, 41, // 2345 * 10000^0
                26, 44, // 6700 * 10000^-1
            ]
        );
        assert_eq!(Decimal::decode_pg_binary(&wire).unwrap(), d);

        // 0.00 -> ndigits=0, weight=0, sign=0, dscale=2
        let z = Decimal::parse("0.00", 2).unwrap();
        let mut zw = Vec::new();
        z.write_pg_binary(&mut zw);
        assert_eq!(zw, [0, 0, 0, 0, 0, 0, 0, 2]);
        assert_eq!(Decimal::decode_pg_binary(&zw).unwrap(), z);

        // -10000.00 -> ndigits=1, weight=1, sign=0x4000, dscale=2, digits=[1]
        let neg_t = Decimal::parse("-10000.00", 2).unwrap();
        let mut nw = Vec::new();
        neg_t.write_pg_binary(&mut nw);
        assert_eq!(nw, [0, 1, 0, 1, 0x40, 0, 0, 2, 0, 1]);
        assert_eq!(Decimal::decode_pg_binary(&nw).unwrap(), neg_t);

        // 0.00005 -> ndigits=1, weight=-2, sign=0, dscale=5, digits=[5000]
        let tiny = Decimal::parse("0.00005", 5).unwrap();
        let mut tw = Vec::new();
        tiny.write_pg_binary(&mut tw);
        assert_eq!(tw, [0, 1, 0xFF, 0xFE, 0, 0, 0, 5, 0x13, 0x88]);
        assert_eq!(Decimal::decode_pg_binary(&tw).unwrap(), tiny);

        // Full round-trip across narrow, negative, fractional, and 38-digit extrema.
        for s in [
            "0",
            "0.0000",
            "1",
            "-1",
            "0.1",
            "-0.00000001",
            "12345.67",
            "-90071992547409.92",
            "12345678901234567890.12345",
            "-9876543210987654321098765432.1234567890",
            "99999999999999999999999999999999999999",
            "-99999999999999999999999999999999999999",
            "0.99999999999999999999999999999999999999",
            "-0.00000000000000000000000000000000000001",
        ] {
            let scale = s.split_once('.').map_or(0, |(_, f)| f.len() as u8);
            let dec = Decimal::parse(s, scale).unwrap();
            let v = Value::Decimal(dec);
            let bytes = v.pg_binary().unwrap();
            let mut streamed = Vec::new();
            assert!(v.write_pg_binary(&mut streamed));
            assert_eq!(bytes, streamed);
            assert_eq!(
                DataType::decode_pg_binary_oid(1700, &bytes)
                    .unwrap()
                    .unwrap(),
                v,
                "OID 1700 roundtrip failed for {s}"
            );
            assert_eq!(
                DataType::decimal(38, dec.scale())
                    .unwrap()
                    .decode_pg_binary(&bytes)
                    .unwrap(),
                v,
                "DataType::Decimal roundtrip failed for {s}"
            );
        }

        // Malformed / non-finite / overflow binary payloads fail cleanly.
        assert!(Decimal::decode_pg_binary(&[0, 0, 0]).is_err()); // truncated
        assert!(Decimal::decode_pg_binary(&[0, 0, 0, 0, 0xC0, 0, 0, 0]).is_err()); // NaN
        assert!(Decimal::decode_pg_binary(&[0, 0, 0, 0, 0xD0, 0, 0, 0]).is_err()); // +Inf
        assert!(Decimal::decode_pg_binary(&[0, 0, 0, 0, 0xF0, 0, 0, 0]).is_err()); // -Inf
        assert!(Decimal::decode_pg_binary(&[0, 1, 0, 0, 0, 0, 0, 0, 0x27, 0x10]).is_err()); // digit 10000
        assert!(matches!(
            Decimal::decode_pg_binary(&[0, 1, 0, 10, 0, 0, 0, 0, 0, 1]),
            Err(Error::NumericOverflow)
        )); // 10^40 > 38 digits
        assert!(matches!(
            Decimal::decode_pg_binary(&[0, 1, 0, 0, 0, 0, 0, 39, 0, 1]),
            Err(Error::NumericOverflow)
        )); // dscale > 38
    }

    #[test]
    fn parse_pg_bool_and_datetime_error_classification() {
        for ok_true in [
            "t", "tr", "tru", "true", "TRUE", " y ", "ye", "yes", "on", "1",
        ] {
            assert!(DataType::parse_pg_bool(ok_true).unwrap(), "{ok_true}");
        }
        for ok_false in [
            "f",
            "fa",
            "fal",
            "fals",
            "false",
            "  FALSE  ",
            "n",
            "no",
            "of",
            "off",
            "0",
        ] {
            assert!(!DataType::parse_pg_bool(ok_false).unwrap(), "{ok_false}");
        }
        for bad in ["", "o", "on_", "off_", "11", "000", "yeah", "nay", "tru e"] {
            assert!(
                matches!(
                    DataType::parse_pg_bool(bad),
                    Err(Error::InvalidValue { .. })
                ),
                "expected InvalidValue for {bad:?}"
            );
        }

        // Calendar/clock range errors return DatetimeFieldOverflow (22008);
        // syntactic mismatches return InvalidDatetimeFormat (22007).
        assert!(matches!(
            Date::parse("1995-02-29"),
            Err(Error::DatetimeFieldOverflow { .. })
        ));
        assert!(matches!(
            Date::parse("2023-13-01"),
            Err(Error::DatetimeFieldOverflow { .. })
        ));
        assert!(matches!(
            Date::parse("not-a-date"),
            Err(Error::InvalidDatetimeFormat { .. })
        ));
        assert!(matches!(
            TimestampMicros::parse("2023-01-01 25:00:00"),
            Err(Error::DatetimeFieldOverflow { .. })
        ));
        assert!(matches!(
            TimestampMicros::parse("2023-02-29 12:00:00"),
            Err(Error::DatetimeFieldOverflow { .. })
        ));
        assert!(matches!(
            TimestampMicros::parse("garbage"),
            Err(Error::InvalidDatetimeFormat { .. })
        ));
    }

    #[test]
    fn decimal_canonical_key_and_pg_bytea_parsing() {
        let d_zero_0 = Decimal::parse("0", 0).unwrap();
        let d_zero_2 = Decimal::parse("0.00", 2).unwrap();
        assert_eq!(d_zero_0.canonical_key(), (0, 0));
        assert_eq!(d_zero_2.canonical_key(), (0, 0));

        let d_one_0 = Decimal::parse("1", 0).unwrap();
        let d_one_1 = Decimal::parse("1.0", 1).unwrap();
        let d_one_2 = Decimal::parse("1.00", 2).unwrap();
        assert_eq!(d_one_0.canonical_key(), d_one_1.canonical_key());
        assert_eq!(d_one_1.canonical_key(), d_one_2.canonical_key());

        let d_neg_1 = Decimal::parse("-1.5", 1).unwrap();
        let d_neg_3 = Decimal::parse("-1.500", 3).unwrap();
        assert_eq!(d_neg_1.canonical_key(), d_neg_3.canonical_key());
        assert_ne!(
            Decimal::parse("10", 0).unwrap().canonical_key(),
            d_one_0.canonical_key()
        );
        assert_ne!(
            Decimal::parse("1.05", 2).unwrap().canonical_key(),
            Decimal::parse("1.5", 1).unwrap().canonical_key()
        );

        assert_eq!(
            DataType::parse_pg_bytea("\\xdead00ff").unwrap(),
            Value::bytes(vec![0xde, 0xad, 0x00, 0xff])
        );
        assert_eq!(
            DataType::parse_pg_bytea("\\xDEADBEEF").unwrap(),
            Value::bytes(vec![0xde, 0xad, 0xbe, 0xef])
        );
        assert_eq!(
            DataType::parse_pg_bytea("\\x").unwrap(),
            Value::bytes(Vec::new())
        );
        assert_eq!(
            DataType::parse_pg_bytea("a\\\\b\\000c\\377").unwrap(),
            Value::bytes(vec![b'a', b'\\', b'b', 0, b'c', 0xff])
        );
        assert_eq!(
            DataType::parse_pg_bytea("hello").unwrap(),
            Value::bytes(b"hello".to_vec())
        );
        for bad in ["\\x1", "\\xzz", "\\xde ad"] {
            assert!(
                matches!(
                    DataType::parse_pg_bytea(bad),
                    Err(Error::InvalidParameterValue { .. })
                ),
                "expected InvalidParameterValue (22023) for {bad:?}"
            );
        }
        for bad in ["\\", "\\q", "\\400", "\\00"] {
            assert!(
                matches!(
                    DataType::parse_pg_bytea(bad),
                    Err(Error::InvalidValue { .. })
                ),
                "expected InvalidValue (22P02) for {bad:?}"
            );
        }
    }

    #[test]
    fn decimal_f64_exact_set_eq_transitivity_and_hash_consistency() {
        use std::cmp::Ordering;
        use std::collections::hash_map::DefaultHasher;
        use std::hash::Hasher;

        let set_hash = |v: &Value| -> u64 {
            let mut h = DefaultHasher::new();
            v.sql_set_hash(&mut h);
            h.finish()
        };

        // Concrete Round 13 non-transitivity triple: A = 2^53 + 1 (Int64), B = 2^53 + 1 (Decimal),
        // C = 2^53 (Float64). Must satisfy A == B, B != C, A != C and A > C, B > C.
        let a = Value::Int64(9_007_199_254_740_993);
        let b = Value::decimal(9_007_199_254_740_993, 0).unwrap();
        let c = Value::float(9_007_199_254_740_992.0);
        assert!(a.sql_set_eq(&b));
        assert!(!b.sql_set_eq(&c));
        assert!(!a.sql_set_eq(&c));
        assert_eq!(a.sql_order_cmp(&b), Ordering::Equal);
        assert_eq!(b.sql_order_cmp(&c), Ordering::Greater);
        assert_eq!(a.sql_order_cmp(&c), Ordering::Greater);

        // Wide decimal equal to an exact dyadic binary fraction `(2^53 - 1) / 2^20`:
        // 9007199254740991 / 1048576 = 8589934591.99999904632568359375 (exact f64!).
        let exact_dyadic_f = 9_007_199_254_740_991.0_f64 / 1_048_576.0_f64;
        let exact_dyadic_d =
            Value::Decimal(Decimal::parse("8589934591.99999904632568359375", 20).unwrap());
        let exact_dyadic_fv = Value::float(exact_dyadic_f);
        assert!(exact_dyadic_d.sql_set_eq(&exact_dyadic_fv));
        assert_eq!(set_hash(&exact_dyadic_d), set_hash(&exact_dyadic_fv));

        let values = vec![
            Value::float(f64::NEG_INFINITY),
            Value::Decimal(Decimal::parse("-99999999999999999999999999999999999999", 0).unwrap()),
            Value::Int64(i64::MIN),
            Value::float(i64::MIN as f64),
            Value::Int64(-9_007_199_254_740_993),
            Value::decimal(-9_007_199_254_740_993, 0).unwrap(),
            Value::float(-9_007_199_254_740_992.0),
            Value::decimal(-50, 2).unwrap(),
            Value::float(-0.5),
            Value::float(-f64::from_bits(1)),
            Value::float(-0.0),
            Value::Int64(0),
            Value::decimal(0, 4).unwrap(),
            Value::float(0.0),
            Value::float(f64::from_bits(1)),
            Value::Decimal(Decimal::parse("0.00000000000000000000000000000000000001", 38).unwrap()),
            Value::decimal(1, 1).unwrap(),
            Value::float(0.1),
            Value::decimal(5, 1).unwrap(),
            Value::float(0.5),
            Value::decimal(1010, 2).unwrap(),
            Value::float(10.1),
            exact_dyadic_d,
            exact_dyadic_fv,
            Value::Int64(9_007_199_254_740_992),
            Value::decimal(900_719_925_474_099_200, 2).unwrap(),
            c,
            a,
            b,
            Value::Int64(i64::MAX),
            Value::float(9_223_372_036_854_775_808.0),
            Value::Decimal(Decimal::parse("99999999999999999999999999999999999999", 0).unwrap()),
            Value::float(1e39),
            Value::float(f64::INFINITY),
            Value::float(f64::NAN),
        ];

        // Verify reflexivity, symmetry, hash/eq consistency, and total preorder transitivity on
        // every triple.
        for x in &values {
            assert!(x.sql_set_eq(x), "reflexivity failed for {x:?}");
            assert_eq!(x.sql_order_cmp(x), Ordering::Equal);
            for y in &values {
                let eq_xy = x.sql_set_eq(y);
                assert_eq!(eq_xy, y.sql_set_eq(x), "symmetry failed for {x:?}, {y:?}");
                if eq_xy {
                    assert_eq!(
                        set_hash(x),
                        set_hash(y),
                        "hash/eq mismatch for {x:?} and {y:?}"
                    );
                }
                let ord_xy = x.sql_order_cmp(y);
                assert_eq!(
                    ord_xy,
                    y.sql_order_cmp(x).reverse(),
                    "antisymmetry failed for {x:?}, {y:?}"
                );
                assert_eq!(
                    eq_xy,
                    ord_xy == Ordering::Equal,
                    "sql_set_eq / sql_order_cmp disagreement for {x:?}, {y:?}"
                );
                for z in &values {
                    let ord_yz = y.sql_order_cmp(z);
                    let ord_xz = x.sql_order_cmp(z);
                    if ord_xy != Ordering::Greater && ord_yz != Ordering::Greater {
                        assert_ne!(
                            ord_xz,
                            Ordering::Greater,
                            "transitivity failed for {x:?} <= {y:?} <= {z:?}"
                        );
                    }
                    if eq_xy && y.sql_set_eq(z) {
                        assert!(
                            x.sql_set_eq(z),
                            "sql_set_eq transitivity failed for {x:?}, {y:?}, {z:?}"
                        );
                    }
                }
            }
        }

        // Sorting reversed slice with `sql_order_cmp` must never panic under total-order checks.
        let mut sorted = values;
        sorted.reverse();
        sorted.sort_by(Value::sql_order_cmp);
        for w in sorted.windows(2) {
            assert_ne!(w[0].sql_order_cmp(&w[1]), Ordering::Greater);
        }
    }
}
