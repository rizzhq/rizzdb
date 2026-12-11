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
use crate::value::{F64, Json, Value};

/// The largest precision of a [`DataType::Decimal`] (an `i64` holds 18 decimal digits).
pub const MAX_DECIMAL_PRECISION: u8 = 18;

/// `10^p` for `p` in `0..=18`.
const POW10: [i64; 19] = {
    let mut t = [1i64; 19];
    let mut i = 1;
    while i < 19 {
        t[i] = t[i - 1] * 10;
        i += 1;
    }
    t
};

/// The largest magnitude of a decimal of 18 digits: `10^18 − 1`.
const MAX_UNITS: i64 = POW10[MAX_DECIMAL_PRECISION as usize] - 1;

/// The largest magnitude of a value of `Decimal(precision, scale)`: `10^precision − 1`;
/// `None` for an invalid type (`precision` outside `1..=18` or `scale > precision`), which
/// the variant's public fields let a caller build. Total.
const fn max_units(precision: u8, scale: u8) -> Option<i64> {
    if precision >= 1 && precision <= MAX_DECIMAL_PRECISION && scale <= precision {
        Some(POW10[precision as usize] - 1)
    } else {
        None
    }
}

/// Column data types (ADR-0010; ADR-0026 adds `Decimal`, `Date` and `Timestamp`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DataType {
    /// 64-bit signed integer.
    Int64,
    /// 64-bit float, canonicalized.
    Float64,
    /// Boolean.
    Bool,
    /// UTF-8 text.
    Text,
    /// Normalized JSON.
    Json,
    /// An exact decimal `units × 10^-scale` with at most `precision` digits
    /// (`1 ≤ precision ≤ 18`, `scale ≤ precision`); built with [`DataType::decimal`].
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
}

/// The physical type of a data type (ADR-0026 decision 2): what storage, kernels and the key
/// encoding dispatch on. Physical order equals logical order for every data type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalType {
    /// `i64`: `Int64`, `Decimal` (units), `Date` (days), `Timestamp` (microseconds).
    I64,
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
}

/// A data type without its parameters ([`Value::kind`], [`DataType::kind`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TypeKind {
    /// [`DataType::Int64`].
    Int64,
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
    /// [`DataType::Bytes`].
    Bytes,
}

/// A borrowed physical value ([`Value::physical`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Physical<'a> {
    /// NULL.
    Null,
    /// The integer of an [`PhysicalType::I64`] type.
    I64(i64),
    /// A float.
    F64(F64),
    /// A boolean.
    Bool(bool),
    /// Text.
    Text(&'a str),
    /// JSON.
    Json(&'a Json),
    /// Raw binary bytes.
    Bytes(&'a [u8]),
}

/// An exact decimal value: `units × 10^-scale`, at most 18 digits (ADR-0026 decision 1).
///
/// The field order makes the derived order compare the scale first, then the units: values of
/// one scale (one column) order numerically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Decimal {
    scale: u8,
    units: i64,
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

impl Decimal {
    /// The decimal `units × 10^-scale`.
    ///
    /// # Errors
    ///
    /// `InvalidValue` for a scale above 18 or more than 18 digits.
    pub fn new(units: i64, scale: u8) -> Result<Decimal> {
        if scale > MAX_DECIMAL_PRECISION {
            return Err(invalid_value(format!("decimal scale {scale} above 18")));
        }
        if units.unsigned_abs() > MAX_UNITS.unsigned_abs() {
            return Err(invalid_value(format!(
                "decimal units {units} above 18 digits"
            )));
        }
        Ok(Decimal { scale, units })
    }

    /// The integer `units` of `units × 10^-scale`.
    pub fn units(self) -> i64 {
        self.units
    }

    /// The scale.
    pub fn scale(self) -> u8 {
        self.scale
    }

    /// Parses `[-+][digits][.digits]` at `scale` (at least one digit, and digits after a
    /// point): at most `scale` fraction digits (padded with zeros, never rounded) and at most 18
    /// digits in all.
    ///
    /// # Errors
    ///
    /// `InvalidValue` for any other text, too many fraction digits or too many digits.
    pub fn parse(text: &str, scale: u8) -> Result<Decimal> {
        let bad = || invalid_value(format!("{text:?} is not a decimal at scale {scale}"));
        if scale > MAX_DECIMAL_PRECISION {
            return Err(bad());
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
        let mut units: i64 = 0;
        let padded = frac
            .bytes()
            .chain(std::iter::repeat(b'0'))
            .take(usize::from(scale));
        for b in int.bytes().chain(padded) {
            units = units
                .checked_mul(10)
                .and_then(|u| u.checked_add(i64::from(b - b'0')))
                .filter(|u| *u <= MAX_UNITS)
                .ok_or_else(bad)?;
        }
        Decimal::new(if negative { -units } else { units }, scale)
    }

    /// The sum of two decimals of one scale; `None` for different scales or more than 18 digits
    /// (used only by `SUM`, ADR-0026 decision 5).
    pub fn checked_add(self, o: Decimal) -> Option<Decimal> {
        if self.scale != o.scale {
            return None;
        }
        Decimal::new(self.units.checked_add(o.units)?, self.scale).ok()
    }

    /// Rescales this decimal to `target_scale` without loss of precision (widening with trailing
    /// zeros when `target_scale > self.scale`, or trimming exact trailing zeros when
    /// `target_scale < self.scale`; ADR-0026).
    ///
    /// # Errors
    ///
    /// Returns `InvalidValue` if `target_scale > 18`, if narrowing would discard non-zero
    /// fractional digits, or if widening overflows 18 decimal digits.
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
        if target_scale < self.scale {
            let delta = usize::from(self.scale - target_scale);
            let factor = POW10[delta];
            if self.units % factor != 0 {
                return Err(invalid_value(format!(
                    "cannot rescale decimal {self} from scale {} to scale {target_scale} without loss",
                    self.scale
                )));
            }
            return Decimal::new(self.units / factor, target_scale);
        }
        let delta = usize::from(target_scale - self.scale);
        let factor = POW10[delta];
        let units = self.units.checked_mul(factor).ok_or_else(|| {
            invalid_value(format!(
                "decimal {self} overflows 18 digits when rescaled to scale {target_scale}"
            ))
        })?;
        Decimal::new(units, target_scale)
    }

    /// Exact numerical comparison of two [`Decimal`] values of arbitrary scales (`0..=18`) via
    /// 128-bit rescaling (`|units| * 10^18 < 10^36 < i128::MAX`, so rescaling never overflows;
    /// ADR-0026).
    pub fn cmp_mixed(self, other: Decimal) -> std::cmp::Ordering {
        if self.scale == other.scale {
            return self.units.cmp(&other.units);
        }
        let max_s = self.scale.max(other.scale);
        let lhs = i128::from(self.units) * i128::from(POW10[usize::from(max_s - self.scale)]);
        let rhs = i128::from(other.units) * i128::from(POW10[usize::from(max_s - other.scale)]);
        lhs.cmp(&rhs)
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.units < 0 { "-" } else { "" };
        let abs = self.units.unsigned_abs();
        if self.scale == 0 {
            return write!(f, "{sign}{abs}");
        }
        let width = usize::from(self.scale);
        let Some(div) = POW10.get(width) else {
            // A scale above 18, which only `Value::from_physical` builds for an invalid type:
            // every `i64` is below `10^19`, so the integer part is 0.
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
            return Err(invalid_value(format!("{y:04}-{m:02}-{d:02} is not a date")));
        }
        let days = days_from_civil(y64, i64::from(m), i64::from(d));
        Date::from_days(i32::try_from(days).expect("in range"))
    }

    /// Days since 1970-01-01.
    pub fn days(self) -> i32 {
        self.0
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
    /// `InvalidValue` for any other text or a date that does not exist.
    pub fn parse(text: &str) -> Result<Date> {
        let bad = || invalid_value(format!("{text:?} is not a date (YYYY-MM-DD)"));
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
    /// `InvalidValue` outside [`TimestampMicros::MIN`]..=[`TimestampMicros::MAX`].
    pub fn from_micros(micros: i64) -> Result<TimestampMicros> {
        if (Self::MIN.0..=Self::MAX.0).contains(&micros) {
            Ok(TimestampMicros(micros))
        } else {
            Err(invalid_value(format!("timestamp {micros} µs out of range")))
        }
    }

    /// Microseconds since 1970-01-01T00:00:00.
    pub fn micros(self) -> i64 {
        self.0
    }

    /// Parses `YYYY-MM-DDTHH:MM:SS` with an optional fraction of 1 to 6 digits.
    ///
    /// # Errors
    ///
    /// `InvalidValue` for any other text or a time that does not exist.
    pub fn parse(text: &str) -> Result<TimestampMicros> {
        let bad = || {
            invalid_value(format!(
                "{text:?} is not a timestamp (YYYY-MM-DDTHH:MM:SS[.ffffff])"
            ))
        };
        let (date, time) = text.split_once('T').ok_or_else(bad)?;
        let date = Date::parse(date).map_err(|_| bad())?;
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
        if h > 23 || mi > 59 || s > 59 || time.contains('.') && !(1..=6).contains(&frac.len()) {
            return Err(bad());
        }
        let us = if frac.is_empty() {
            0
        } else {
            num(frac)? * POW10[6 - frac.len()]
        };
        let micros =
            i64::from(date.days()) * MICROS_PER_DAY + ((h * 60 + mi) * 60 + s) * 1_000_000 + us;
        TimestampMicros::from_micros(micros)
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

impl DataType {
    /// The physical type (ADR-0026 decision 2).
    #[inline]
    pub const fn physical(self) -> PhysicalType {
        match self {
            DataType::Int64 | DataType::Decimal { .. } | DataType::Date | DataType::Timestamp => {
                PhysicalType::I64
            }
            DataType::Float64 => PhysicalType::F64,
            DataType::Bool => PhysicalType::Bool,
            DataType::Text => PhysicalType::Text,
            DataType::Json => PhysicalType::Json,
            DataType::Bytes => PhysicalType::Bytes,
        }
    }

    /// For an `I64` type, the integers that are values of it, inclusive
    /// (`Value::try_from_physical(self, Physical::I64(v))` is `Some` exactly inside): all of
    /// `i64` for `Int64`, `±(10^p − 1)` units for `Decimal(p, s)`, the day and microsecond
    /// numbers of 0001-01-01..=9999-12-31 for `Date` and `Timestamp`. `None` for other types
    /// and for an invalid `Decimal` ([`DataType::is_valid`]).
    pub const fn i64_range(self) -> Option<(i64, i64)> {
        match self {
            DataType::Int64 => Some((i64::MIN, i64::MAX)),
            DataType::Decimal { precision, scale } => match max_units(precision, scale) {
                Some(m) => Some((-m, m)),
                None => None,
            },
            DataType::Date => Some((Date::MIN.0 as i64, Date::MAX.0 as i64)),
            DataType::Timestamp => Some((TimestampMicros::MIN.0, TimestampMicros::MAX.0)),
            _ => None,
        }
    }

    /// The type without its parameters.
    pub const fn kind(self) -> TypeKind {
        match self {
            DataType::Int64 => TypeKind::Int64,
            DataType::Float64 => TypeKind::Float64,
            DataType::Bool => TypeKind::Bool,
            DataType::Text => TypeKind::Text,
            DataType::Json => TypeKind::Json,
            DataType::Decimal { .. } => TypeKind::Decimal,
            DataType::Date => TypeKind::Date,
            DataType::Timestamp => TypeKind::Timestamp,
            DataType::Bytes => TypeKind::Bytes,
        }
    }

    /// The decimal type of `precision` digits, `scale` of them after the point.
    ///
    /// # Errors
    ///
    /// `InvalidSchema` unless `1 ≤ precision ≤ 18` and `scale ≤ precision`.
    pub fn decimal(precision: u8, scale: u8) -> Result<DataType> {
        if !(1..=MAX_DECIMAL_PRECISION).contains(&precision) || scale > precision {
            return Err(Error::InvalidSchema {
                message: format!("Decimal({precision}, {scale}): needs 1 ≤ p ≤ 18 and s ≤ p"),
            });
        }
        Ok(DataType::Decimal { precision, scale })
    }

    /// Whether the type's parameters are valid (a decoded or user-built `Decimal` has
    /// `1 ≤ precision ≤ 18` and `scale ≤ precision`; the other types have none).
    pub fn is_valid(self) -> bool {
        match self {
            DataType::Decimal { precision, scale } => DataType::decimal(precision, scale).is_ok(),
            _ => true,
        }
    }

    /// Whether a non-NULL `v` is a value of this type: same kind, for decimals the column's
    /// scale and at most its precision in digits (dates and timestamps are range-checked at
    /// construction). NULL: `false` (nullability is the column's rule); an invalid `Decimal`
    /// type ([`DataType::is_valid`]) admits nothing.
    #[inline]
    pub fn admits(self, v: &Value) -> bool {
        match (self, v) {
            (DataType::Int64, Value::Int64(_))
            | (DataType::Float64, Value::Float64(_))
            | (DataType::Bool, Value::Bool(_))
            | (DataType::Text, Value::Text(_))
            | (DataType::Json, Value::Json(_))
            | (DataType::Date, Value::Date(_))
            | (DataType::Timestamp, Value::Timestamp(_))
            | (DataType::Bytes, Value::Bytes(_)) => true,
            (DataType::Decimal { precision, scale }, Value::Decimal(d)) => {
                max_units(precision, scale)
                    .is_some_and(|m| d.scale == scale && d.units.unsigned_abs() <= m.unsigned_abs())
            }
            _ => false,
        }
    }

    /// Whether the type can be a primary-key column (ADR-0025): `Int64`, `Bool`, `Text`,
    /// `Decimal`, `Date`, `Timestamp`.
    pub fn is_key_type(self) -> bool {
        !matches!(self, DataType::Float64 | DataType::Json | DataType::Bytes)
    }

    /// Whether the type can be a bitmap-index column: the key types.
    pub fn is_index_type(self) -> bool {
        self.is_key_type()
    }

    /// Whether a bitmap-index position on a column of the type can be banded (ADR-0033 decision
    /// 3): `Int64`, `Decimal`, `Date`, `Timestamp`.
    pub fn is_bandable(self) -> bool {
        matches!(
            self,
            DataType::Int64 | DataType::Decimal { .. } | DataType::Date | DataType::Timestamp
        )
    }

    /// Whether the type can be a column of an ordered index (ADR-0029 decision 2): the key
    /// types and `Float64`.
    pub fn is_ordered_index_type(self) -> bool {
        self.is_key_type() || self == DataType::Float64
    }

    /// Whether values of the type have an order queries may use (`<`, `ORDER BY`, `MIN`):
    /// every type but `Json` and `Bytes`.
    pub fn is_orderable(self) -> bool {
        !matches!(self, DataType::Json | DataType::Bytes)
    }

    /// Whether values of `a` and `b` may be compared when a query is built: same kind and,
    /// for decimals, the same scale (precision is irrelevant to comparison).
    pub fn comparable(a: DataType, b: DataType) -> bool {
        match (a, b) {
            (DataType::Decimal { scale: x, .. }, DataType::Decimal { scale: y, .. }) => x == y,
            _ => a.kind() == b.kind(),
        }
    }

    /// Common output type for two expression branches (e.g. `CASE` / `COALESCE`, ADR-0026):
    /// exact equality for non-decimals, or a decimal at the wider scale for two decimals
    /// (`precision = max(p1, p2)` when scales match, `MAX_DECIMAL_PRECISION` when rescaling).
    /// Returns `None` for incompatible types.
    pub fn common_type(self, other: DataType) -> Option<DataType> {
        if self == other {
            return Some(self);
        }
        match (self, other) {
            (
                DataType::Decimal {
                    precision: p1,
                    scale: s1,
                },
                DataType::Decimal {
                    precision: p2,
                    scale: s2,
                },
            ) => Some(DataType::Decimal {
                precision: if s1 == s2 {
                    p1.max(p2)
                } else {
                    MAX_DECIMAL_PRECISION
                },
                scale: s1.max(s2),
            }),
            _ => None,
        }
    }

    /// The binding type of a literal (`None` for NULL): its kind's type, a decimal as
    /// `Decimal(18, its scale)`. Only for binding, never for a column check.
    pub fn of_literal(v: &Value) -> Option<DataType> {
        Some(match v {
            Value::Null => return None,
            Value::Bool(_) => DataType::Bool,
            Value::Int64(_) => DataType::Int64,
            Value::Float64(_) => DataType::Float64,
            Value::Text(_) => DataType::Text,
            Value::Json(_) => DataType::Json,
            Value::Decimal(d) => DataType::Decimal {
                precision: MAX_DECIMAL_PRECISION,
                scale: d.scale,
            },
            Value::Date(_) => DataType::Date,
            Value::Timestamp(_) => DataType::Timestamp,
            Value::Bytes(_) => DataType::Bytes,
        })
    }

    /// The result type of `SUM` over the type: `Int64` → `Int64`, `Float64` → `Float64`,
    /// `Decimal(_, s)` → `Decimal(18, s)`; `None` where `SUM` is rejected.
    pub fn sum_type(self) -> Option<DataType> {
        match self {
            DataType::Int64 | DataType::Float64 => Some(self),
            DataType::Decimal { scale, .. } => Some(DataType::Decimal {
                precision: MAX_DECIMAL_PRECISION,
                scale,
            }),
            _ => None,
        }
    }

    /// The result type of `AVG` over the type: `Float64` for `Int64`, `Float64` and
    /// `Decimal`; `None` where `AVG` is rejected.
    pub fn avg_type(self) -> Option<DataType> {
        match self {
            DataType::Int64 | DataType::Float64 | DataType::Decimal { .. } => {
                Some(DataType::Float64)
            }
            _ => None,
        }
    }

    /// The `SUM` result from the exact `i128` sum of the physical integers of a column of this
    /// type (`Int64`: fits `i64`; `Decimal(_, s)`: at most 18 digits, as `Decimal(18, s)`).
    ///
    /// # Errors
    ///
    /// `NumericOverflow` beyond the result type; `InvalidQuery` for a type whose `SUM` is not
    /// an integer sum.
    pub fn sum_finish(self, sum: i128) -> Result<Value> {
        match self {
            DataType::Int64 => i64::try_from(sum)
                .map(Value::Int64)
                .map_err(|_| Error::NumericOverflow),
            DataType::Decimal { scale, .. } => i64::try_from(sum)
                .ok()
                .and_then(|units| Decimal::new(units, scale).ok())
                .map(Value::Decimal)
                .ok_or(Error::NumericOverflow),
            t => Err(Error::InvalidQuery {
                message: format!("SUM({t:?}) has no integer sum"),
            }),
        }
    }

    /// The `AVG` result (`Float64`) from the exact `i128` sum and the count: one conversion of
    /// the sum, divided once by `count` or, for `Decimal(_, s)`, by `count × 10^s` (computed
    /// exactly in `u128`, then converted).
    pub fn avg_finish(self, sum: i128, count: u64) -> f64 {
        let divisor = match self {
            DataType::Decimal { scale, .. } => match POW10.get(usize::from(scale)) {
                Some(p) => u128::from(count) * u128::from(p.unsigned_abs()),
                // The scale of an invalid type (above 18): the same quotient in `f64`.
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
            DataType::Int64 => Value::Int64(text.parse().map_err(|_| bad())?),
            DataType::Float64 => Value::float(text.parse().map_err(|_| bad())?),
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
        })
    }

    /// Parses a SQL fixed-point decimal literal (e.g. `12345678901234.5678`) directly into this
    /// type when it is a `DECIMAL` type, returning `Ok(None)` for non-decimal types (`ADR-0026`).
    pub fn parse_decimal_literal(self, text: &str) -> Result<Option<Value>> {
        match self {
            DataType::Decimal { .. } => self.parse_value(text).map(Some),
            _ => Ok(None),
        }
    }

    /// Resolves a non-parameterized SQL type name (ASCII case-insensitive) to its [`DataType`].
    pub fn from_sql_name(name: &str) -> Option<Self> {
        match name.to_ascii_uppercase().as_str() {
            "INT" | "INTEGER" | "BIGINT" | "INT64" => Some(Self::Int64),
            "FLOAT" | "DOUBLE" | "FLOAT64" | "REAL" => Some(Self::Float64),
            "BOOL" | "BOOLEAN" => Some(Self::Bool),
            "TEXT" | "VARCHAR" | "STRING" => Some(Self::Text),
            "JSON" => Some(Self::Json),
            "DATE" => Some(Self::Date),
            "TIMESTAMP" => Some(Self::Timestamp),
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
            Self::Text => 25,             // TEXTOID
            Self::Json => 114,            // JSONOID
            Self::Float64 => 701,         // FLOAT8OID
            Self::Date => 1082,           // DATEOID
            Self::Timestamp => 1114,      // TIMESTAMPOID
            Self::Decimal { .. } => 1700, // NUMERICOID
        }
    }

    /// Maps a PostgreSQL wire type OID to a RizzDB [`DataType`], if supported.
    pub fn from_pg_oid(oid: i32) -> Option<Self> {
        match oid {
            16 => Some(Self::Bool),
            17 => Some(Self::Bytes),
            20 | 21 | 23 => Some(Self::Int64),
            19 | 25 | 1042 | 1043 => Some(Self::Text),
            114 | 3802 => Some(Self::Json),
            700 | 701 => Some(Self::Float64),
            1082 => Some(Self::Date),
            1114 | 1184 => Some(Self::Timestamp),
            1700 => Some(Self::Decimal {
                precision: MAX_DECIMAL_PRECISION,
                scale: 6,
            }),
            _ => None,
        }
    }

    /// Decodes a PostgreSQL v3 text parameter cell from an explicit wire type `oid` when the
    /// SQL statement did not constrain the parameter's exact [`DataType`]. Preserves the literal's
    /// fractional scale for `NUMERICOID` (1700). Returns `None` if `oid` is `0` or unrecognized.
    pub fn decode_pg_text_oid(oid: i32, text: &str) -> Option<Result<Value>> {
        if oid == 1700 {
            let scale = text.split_once('.').map_or(0usize, |(_, f)| f.len());
            let res = u8::try_from(scale)
                .map_err(|_| {
                    invalid_value(format!(
                        "{text:?} has too many fractional digits for Decimal"
                    ))
                })
                .and_then(|s| Decimal::parse(text, s).map(Value::Decimal));
            return Some(res);
        }
        Self::from_pg_oid(oid).map(|dt| dt.parse_value(text))
    }

    /// Fixed PostgreSQL `RowDescription` type size (`-1` for variable-length types).
    pub fn pg_type_size(self) -> i16 {
        match self {
            Self::Bool => 1,
            Self::Date => 4,
            Self::Int64 | Self::Float64 | Self::Timestamp => 8,
            Self::Text | Self::Json | Self::Bytes | Self::Decimal { .. } => -1,
        }
    }

    /// Whether this type supports PostgreSQL v3 binary wire format in `RowDescription` / `DataRow`.
    pub fn pg_supports_binary(self) -> bool {
        !matches!(self, Self::Decimal { .. })
    }

    /// Decodes a PostgreSQL v3 binary parameter cell when the client declared `oid` explicitly.
    /// Returns `None` if `oid` is `0` (unspecified) or unrecognized.
    pub fn decode_pg_binary_oid(oid: i32, bytes: &[u8]) -> Option<Result<Value>> {
        const PG_EPOCH_DAYS_OFFSET: i32 = 10_957;
        const PG_EPOCH_MICROS_OFFSET: i64 = 946_684_800_000_000;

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
                .map(|arr: [u8; 2]| Value::Int64(i64::from(i16::from_be_bytes(arr))))
                .map_err(|_| invalid_value("binary INT2 expects 2 bytes")),
            23 => bytes
                .try_into()
                .map(|arr: [u8; 4]| Value::Int64(i64::from(i32::from_be_bytes(arr))))
                .map_err(|_| invalid_value("binary INT4 expects 4 bytes")),
            20 => bytes
                .try_into()
                .map(|arr: [u8; 8]| Value::Int64(i64::from_be_bytes(arr)))
                .map_err(|_| invalid_value("binary INT8 expects 8 bytes")),
            700 => bytes
                .try_into()
                .map(|arr: [u8; 4]| Value::float(f64::from(f32::from_be_bytes(arr))))
                .map_err(|_| invalid_value("binary FLOAT4 expects 4 bytes")),
            701 => bytes
                .try_into()
                .map(|arr: [u8; 8]| Value::float(f64::from_be_bytes(arr)))
                .map_err(|_| invalid_value("binary FLOAT8 expects 8 bytes")),
            17 => Ok(Value::bytes(bytes.to_vec())),
            19 | 25 | 705 | 1042 | 1043 => std::str::from_utf8(bytes)
                .map(Value::text)
                .map_err(|e| invalid_value(format!("invalid UTF-8 binary text: {e}"))),
            114 => std::str::from_utf8(bytes)
                .map_err(|e| invalid_value(format!("invalid UTF-8 binary json: {e}")))
                .and_then(|s| Self::Json.parse_value(s)),
            3802 => {
                let payload = bytes.strip_prefix(&[1]).unwrap_or(bytes);
                std::str::from_utf8(payload)
                    .map_err(|e| invalid_value(format!("invalid UTF-8 binary jsonb: {e}")))
                    .and_then(|s| Self::Json.parse_value(s))
            }
            1082 => bytes
                .try_into()
                .map_err(|_| invalid_value("binary DATE expects 4 bytes"))
                .and_then(|arr: [u8; 4]| {
                    Value::date_days(i32::from_be_bytes(arr).saturating_add(PG_EPOCH_DAYS_OFFSET))
                }),
            1114 | 1184 => bytes
                .try_into()
                .map_err(|_| invalid_value("binary TIMESTAMP expects 8 bytes"))
                .and_then(|arr: [u8; 8]| {
                    Value::timestamp_micros(
                        i64::from_be_bytes(arr).saturating_add(PG_EPOCH_MICROS_OFFSET),
                    )
                }),
            _ => return None,
        })
    }

    /// Decodes a PostgreSQL v3 binary parameter cell according to this [`DataType`].
    pub fn decode_pg_binary(self, bytes: &[u8]) -> Result<Value> {
        const PG_EPOCH_DAYS_OFFSET: i32 = 10_957;
        const PG_EPOCH_MICROS_OFFSET: i64 = 946_684_800_000_000;

        match self {
            Self::Bool if bytes.len() == 1 => Ok(Value::Bool(bytes[0] != 0)),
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
            Self::Float64 if bytes.len() == 8 => {
                let arr: [u8; 8] = bytes.try_into().expect("8 bytes");
                Ok(Value::float(f64::from_be_bytes(arr)))
            }
            Self::Float64 if bytes.len() == 4 => {
                let arr: [u8; 4] = bytes.try_into().expect("4 bytes");
                Ok(Value::float(f64::from(f32::from_be_bytes(arr))))
            }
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
            Self::Json => {
                let s = std::str::from_utf8(bytes)
                    .map_err(|e| invalid_value(format!("invalid UTF-8 binary json: {e}")))?;
                Self::Json.parse_value(s)
            }
            Self::Text => {
                let s = std::str::from_utf8(bytes)
                    .map_err(|e| invalid_value(format!("invalid UTF-8 binary text: {e}")))?;
                Ok(Value::text(s))
            }
            other => Err(invalid_value(format!(
                "unsupported binary parameter length {} for {other:?}",
                bytes.len()
            ))),
        }
    }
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
    /// Formats `self` in PostgreSQL v3 text wire format (`None` for SQL `NULL`).
    pub fn pg_text(&self) -> Option<String> {
        match self {
            Value::Null => None,
            Value::Bool(true) => Some("t".to_owned()),
            Value::Bool(false) => Some("f".to_owned()),
            Value::Int64(n) => Some(n.to_string()),
            Value::Float64(f) => Some(f.get().to_string()),
            Value::Text(s) => Some(s.as_ref().to_owned()),
            Value::Json(j) => Some(j.as_str().to_owned()),
            Value::Decimal(d) => Some(d.to_string()),
            Value::Date(d) => Some(d.to_string()),
            Value::Timestamp(t) => Some(t.to_string()),
            Value::Bytes(b) => Some(bytes_to_pg_hex(b)),
        }
    }

    /// Encodes `self` in PostgreSQL v3 binary wire format (`None` for SQL `NULL`).
    pub fn pg_binary(&self) -> Option<Vec<u8>> {
        const PG_EPOCH_DAYS_OFFSET: i32 = 10_957;
        const PG_EPOCH_MICROS_OFFSET: i64 = 946_684_800_000_000;

        match self {
            Value::Null => None,
            Value::Bool(b) => Some(vec![u8::from(*b)]),
            Value::Int64(n) => Some(n.to_be_bytes().to_vec()),
            Value::Float64(f) => Some(f.get().to_be_bytes().to_vec()),
            Value::Text(s) => Some(s.as_bytes().to_vec()),
            Value::Json(j) => Some(j.as_str().as_bytes().to_vec()),
            Value::Bytes(b) => Some(b.as_ref().to_vec()),
            Value::Date(d) => Some(
                d.days()
                    .saturating_sub(PG_EPOCH_DAYS_OFFSET)
                    .to_be_bytes()
                    .to_vec(),
            ),
            Value::Timestamp(t) => Some(
                t.micros()
                    .saturating_sub(PG_EPOCH_MICROS_OFFSET)
                    .to_be_bytes()
                    .to_vec(),
            ),
            Value::Decimal(d) => Some(d.to_string().into_bytes()),
        }
    }

    /// Appends `self` in PostgreSQL v3 text wire format to `out`, returning `false` for SQL `NULL`.
    pub fn write_pg_text(&self, out: &mut Vec<u8>) -> bool {
        use std::io::Write as _;
        match self {
            Value::Null => return false,
            Value::Bool(true) => out.push(b't'),
            Value::Bool(false) => out.push(b'f'),
            Value::Int64(n) => {
                let _ = write!(out, "{n}");
            }
            Value::Float64(f) => {
                let _ = write!(out, "{}", f.get());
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
                let _ = write!(out, "{t}");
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
        }
        true
    }

    /// Appends `self` in PostgreSQL v3 binary wire format to `out`, returning `false` for SQL `NULL`.
    pub fn write_pg_binary(&self, out: &mut Vec<u8>) -> bool {
        use std::io::Write as _;
        const PG_EPOCH_DAYS_OFFSET: i32 = 10_957;
        const PG_EPOCH_MICROS_OFFSET: i64 = 946_684_800_000_000;

        match self {
            Value::Null => return false,
            Value::Bool(b) => out.push(u8::from(*b)),
            Value::Int64(n) => out.extend_from_slice(&n.to_be_bytes()),
            Value::Float64(f) => out.extend_from_slice(&f.get().to_be_bytes()),
            Value::Text(s) => out.extend_from_slice(s.as_bytes()),
            Value::Json(j) => out.extend_from_slice(j.as_str().as_bytes()),
            Value::Bytes(b) => out.extend_from_slice(b.as_ref()),
            Value::Date(d) => {
                out.extend_from_slice(&d.days().saturating_sub(PG_EPOCH_DAYS_OFFSET).to_be_bytes())
            }
            Value::Timestamp(t) => out.extend_from_slice(
                &t.micros()
                    .saturating_sub(PG_EPOCH_MICROS_OFFSET)
                    .to_be_bytes(),
            ),
            Value::Decimal(d) => {
                let _ = write!(out, "{d}");
            }
        }
        true
    }

    /// The borrowed physical value (ADR-0026 decision 2).
    #[inline]
    pub fn physical(&self) -> Physical<'_> {
        match self {
            Value::Null => Physical::Null,
            Value::Bool(b) => Physical::Bool(*b),
            Value::Int64(n) => Physical::I64(*n),
            Value::Float64(x) => Physical::F64(*x),
            Value::Text(s) => Physical::Text(s),
            Value::Json(j) => Physical::Json(j),
            Value::Decimal(d) => Physical::I64(d.units),
            Value::Date(d) => Physical::I64(i64::from(d.0)),
            Value::Timestamp(t) => Physical::I64(t.0),
            Value::Bytes(b) => Physical::Bytes(b),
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
            (DataType::Int64, Physical::I64(n)) => Value::Int64(n),
            (DataType::Decimal { scale, .. }, Physical::I64(units)) => {
                debug_assert!(Decimal::new(units, scale).is_ok(), "decimal in range");
                Value::Decimal(Decimal { scale, units })
            }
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
            (DataType::Float64, Physical::F64(x)) => Value::Float64(x),
            (DataType::Bool, Physical::Bool(b)) => Value::Bool(b),
            (DataType::Text, Physical::Text(s)) => Value::text(s),
            (DataType::Json, Physical::Json(j)) => Value::Json(j.clone()),
            (DataType::Bytes, Physical::Bytes(b)) => Value::bytes(b),
            (t, p) => panic!("{p:?} is not a physical value of {t:?}"),
        }
    }

    /// The value of type `t` whose physical value is `p`, or `None` if `p` is not of `t`'s
    /// physical type or `t` does not admit the value (a decimal beyond its precision, a date or
    /// timestamp out of range): the check of storage decoders, which read integers of any
    /// `I64` type and must refuse those that are no value of the column's type.
    #[inline]
    pub fn try_from_physical(t: DataType, p: Physical<'_>) -> Option<Value> {
        let v = match (t, p) {
            (_, Physical::Null) => return Some(Value::Null),
            (DataType::Decimal { scale, .. }, Physical::I64(units)) => {
                Value::Decimal(Decimal::new(units, scale).ok()?)
            }
            (DataType::Date, Physical::I64(days)) => {
                Value::Date(Date::from_days(i32::try_from(days).ok()?).ok()?)
            }
            (DataType::Timestamp, Physical::I64(us)) => {
                Value::Timestamp(TimestampMicros::from_micros(us).ok()?)
            }
            (DataType::Int64, Physical::I64(_))
            | (DataType::Float64, Physical::F64(_))
            | (DataType::Bool, Physical::Bool(_))
            | (DataType::Text, Physical::Text(_))
            | (DataType::Json, Physical::Json(_))
            | (DataType::Bytes, Physical::Bytes(_)) => Value::from_physical(t, p),
            _ => return None,
        };
        t.admits(&v).then_some(v)
    }

    /// The value as a literal in a plan's text (`EXPLAIN`): `NULL`, `true`, `3`, the float's
    /// `Debug` form, `'text'`, `json'…'`, `decimal'12.50'`, `date'2024-10-04'`,
    /// `timestamp'2024-10-04T12:00:00'`, `bytes'\x...'`.
    pub fn literal_text(&self) -> String {
        match self {
            Value::Null => "NULL".to_owned(),
            Value::Bool(b) => b.to_string(),
            Value::Int64(i) => i.to_string(),
            Value::Float64(f) => format!("{:?}", f.get()),
            Value::Text(s) => format!("'{s}'"),
            Value::Json(j) => format!("json'{}'", j.as_str()),
            Value::Decimal(d) => format!("decimal'{d}'"),
            Value::Date(d) => format!("date'{d}'"),
            Value::Timestamp(t) => format!("timestamp'{t}'"),
            Value::Bytes(b) => format!("bytes'{}'", bytes_to_pg_hex(b)),
        }
    }

    /// The decimal value `units × 10^-scale`.
    ///
    /// # Errors
    ///
    /// `InvalidValue` above 18 digits or for a scale above 18.
    pub fn decimal(units: i64, scale: u8) -> Result<Value> {
        Decimal::new(units, scale).map(Value::Decimal)
    }

    /// Type-checked SQL comparison (`NULL` propagates as `Ok(None)`, mixed-scale [`Decimal`]s
    /// compare exactly via [`Decimal::cmp_mixed`], and incompatible types return
    /// [`Error::InvalidQuery`]; ADR-0026).
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidQuery` when `self` and `other` are non-NULL values of different
    /// [`TypeKind`]s.
    pub fn sql_cmp_mixed(&self, other: &Self) -> Result<Option<std::cmp::Ordering>> {
        if *self == Value::Null || *other == Value::Null {
            return Ok(None);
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

    /// Coerces `self` losslessly to `target` (ADR-0026): `Value::Null` and already-admitted
    /// values pass through unchanged; `Value::Decimal` widens its scale via [`Decimal::rescale`].
    ///
    /// # Errors
    ///
    /// Returns `InvalidValue` if `self` cannot be represented as `target` without loss or
    /// overflow.
    pub fn coerce_to_type(self, target: DataType) -> Result<Value> {
        if self == Value::Null || target.admits(&self) {
            return Ok(self);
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
            (other, target) => Err(invalid_value(format!(
                "cannot coerce {other:?} to {target:?}"
            ))),
        }
    }

    /// Coerces numeric literals (`Int64`, `Float64`, or wider/narrower `Decimal`) to a target
    /// `Decimal` column type during SQL `INSERT`/`UPDATE`. Non-numeric or already-admitted values
    /// are returned unchanged so normal schema validation reports `TypeMismatch`.
    ///
    /// # Errors
    ///
    /// Returns `InvalidValue` if a numeric literal overflows the target `Decimal` precision/scale.
    pub fn coerce_numeric_literal(self, target: DataType) -> Result<Value> {
        if self == Value::Null || target.admits(&self) {
            return Ok(self);
        }
        match (self, target) {
            (Value::Int64(n), DataType::Decimal { .. }) => target.parse_value(&n.to_string()),
            (Value::Float64(f), DataType::Decimal { scale, .. }) => {
                let s = f.get().to_string();
                if s.contains(['e', 'E']) {
                    let fixed = format!("{:.*}", usize::from(scale), f.get());
                    target.parse_value(&fixed)
                } else {
                    target.parse_value(&s)
                }
            }
            (Value::Decimal(d), DataType::Decimal { .. }) => {
                Value::Decimal(d).coerce_to_type(target)
            }
            (other, _) => Ok(other),
        }
    }

    /// Accumulates a non-null numeric value (`Int64`, `Float64`, or `Decimal`) into a running
    /// `SUM` accumulator (`ADR-0026` type dispatch).
    ///
    /// # Errors
    ///
    /// Returns `InvalidQuery` for non-numeric inputs, mixed numeric families, or overflow.
    pub fn sum_accum(acc: Option<Value>, val: &Value) -> Result<Value> {
        let err = |msg: String| Error::InvalidQuery { message: msg };
        match (acc, val) {
            (None, Value::Int64(x)) => Ok(Value::Int64(*x)),
            (Some(Value::Int64(a)), Value::Int64(x)) => a
                .checked_add(*x)
                .map(Value::Int64)
                .ok_or_else(|| err("SUM integer overflow".to_owned())),
            (None, Value::Float64(f)) => Ok(Value::float(f.get())),
            (Some(Value::Float64(a)), Value::Float64(f)) => Ok(Value::float(a.get() + f.get())),
            (None, Value::Decimal(d)) => Ok(Value::Decimal(*d)),
            (Some(Value::Decimal(a)), Value::Decimal(b)) => {
                let target_scale = a.scale().max(b.scale());
                let aa = a
                    .rescale(target_scale)
                    .map_err(|e| err(format!("SUM decimal overflow: {e}")))?;
                let bb = b
                    .rescale(target_scale)
                    .map_err(|e| err(format!("SUM decimal overflow: {e}")))?;
                aa.checked_add(bb)
                    .map(Value::Decimal)
                    .ok_or_else(|| err("SUM decimal overflow".to_owned()))
            }
            (Some(_), Value::Int64(_) | Value::Float64(_) | Value::Decimal(_)) => {
                Err(err("SUM expression produced mixed numeric types".to_owned()))
            }
            (_, other) => Err(err(format!(
                "SUM requires numeric expression, found {other:?}"
            ))),
        }
    }

    /// Converts a numeric [`Value`] (`Int64`, `Float64`, or `Decimal`) to `f64` for `AVG`.
    pub fn as_numeric_f64(&self) -> Option<f64> {
        match self {
            Value::Int64(x) => Some(*x as f64),
            Value::Float64(f) => Some(f.get()),
            Value::Decimal(d) => Some(d.units() as f64 / 10_f64.powi(i32::from(d.scale()))),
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
        assert!(DataType::decimal(0, 0).is_err());
        assert!(DataType::decimal(19, 0).is_err());
        assert!(DataType::decimal(4, 5).is_err());
        assert_eq!(
            dec(18, 18),
            DataType::Decimal {
                precision: 18,
                scale: 18
            }
        );
        assert!(
            !DataType::Decimal {
                precision: 3,
                scale: 4
            }
            .is_valid()
        );
        assert!(DataType::Date.is_valid() && dec(1, 0).is_valid());
    }

    /// A decimal of a scale above 18 (which only `Value::from_physical` builds, unchecked in
    /// release, for a hand-built invalid type) displays instead of indexing `POW10` out of bounds;
    /// its integer part is 0, as every `i64` is below `10^19`. In a release build the value is
    /// read back through `from_physical` too (a debug build refuses it there).
    #[test]
    fn a_decimal_of_a_scale_above_18_displays() {
        let at = |units, scale| Decimal { scale, units }.to_string();
        assert_eq!(at(5, 19), "0.0000000000000000005");
        assert_eq!(at(-5, 19), "-0.0000000000000000005");
        assert_eq!(at(i64::MIN, 19), "-0.9223372036854775808");
        assert_eq!(at(0, 20), "0.00000000000000000000");
        assert_eq!(at(7, 255), format!("0.{}7", "0".repeat(254)));
        // Valid scales are unchanged.
        assert_eq!(at(-123_456, 3), "-123.456");
        assert_eq!(at(MAX_UNITS, 18), "0.999999999999999999");
        if !cfg!(debug_assertions) {
            let t = DataType::Decimal {
                precision: 19,
                scale: 19,
            };
            let Value::Decimal(d) = Value::from_physical(t, Physical::I64(5)) else {
                panic!("not a decimal")
            };
            assert_eq!(d.to_string(), "0.0000000000000000005");
        }
    }

    /// A `Decimal` type built by hand outside `1 ≤ p ≤ 18`, `s ≤ p` (the variant's fields are
    /// public) admits no value and has no integer range, and the public functions over it return
    /// their errors instead of indexing `POW10` out of bounds.
    #[test]
    fn an_invalid_decimal_type_panics_nowhere() {
        use crate::{Bands, Column, ColumnId, Key, ValueRange};
        use std::ops::Bound;
        let invalid = |precision, scale| DataType::Decimal { precision, scale };
        // The `f64` path of an invalid scale: exact, as `10^19`, `2 × 10^19` and the one division
        // are (in debug and release builds alike).
        assert_eq!(invalid(19, 19).avg_finish(10, 2), 5e-19);
        for t in [
            invalid(19, 0),
            invalid(255, 255),
            invalid(0, 0),
            invalid(4, 5),
        ] {
            let DataType::Decimal { scale, .. } = t else {
                unreachable!()
            };
            let v = Value::decimal(0, scale.min(18)).unwrap();
            assert!(!t.is_valid() && !t.admits(&v), "{t:?}");
            assert_eq!(t.i64_range(), None, "{t:?}");
            assert_eq!(Value::try_from_physical(t, Physical::I64(0)), None);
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
        let max = MAX_UNITS;
        assert!(dec(18, 0).admits(&Value::decimal(max, 0).unwrap()));
        assert!(Value::decimal(max + 1, 0).is_err());
        assert!(Value::decimal(-max - 1, 0).is_err());
        assert!(Value::decimal(0, 19).is_err());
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
            ("12.50", 2, 1_250),
            ("-12.50", 2, -1_250),
            ("0.05", 2, 5),
            ("-0.05", 2, -5),
            ("7", 0, 7),
            ("0.000000000000000001", 18, 1),
        ] {
            let d = Decimal::parse(text, scale).unwrap();
            assert_eq!((d.units(), d.scale()), (units, scale));
            assert_eq!(d.to_string(), text);
        }
        assert_eq!(Decimal::parse("12.5", 2).unwrap().units(), 1_250);
        assert_eq!(Decimal::parse("+3", 1).unwrap().units(), 30);
        assert_eq!(Decimal::parse(".5", 1).unwrap().units(), 5);
        for bad in ["", "-", ".", "1.", "1.234", "1e3", "--1", " 1", "1,5"] {
            assert!(Decimal::parse(bad, 2).is_err(), "{bad:?}");
        }
        assert!(
            Decimal::parse("1000000000000000000", 0).is_err(),
            "19 digits"
        );
        assert_eq!(dec(4, 2).parse_value("12.50"), Value::decimal(1_250, 2));
        assert!(
            dec(3, 2).parse_value("12.50").is_err(),
            "above the precision"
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
        for bad in [
            "2024-10-04",
            "2024-10-04T24:00:00",
            "2024-10-04T12:60:00",
            "2024-10-04T12:00:00.",
            "2024-10-04T12:00:00.1234567",
            "2024-10-04 12:00:00",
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
            DataType::Date,
            DataType::Timestamp,
        ];
        let keys: Vec<_> = all.iter().filter(|t| t.is_key_type()).collect();
        assert_eq!(keys.len(), 6);
        assert!(all.iter().all(|t| t.is_key_type() == t.is_index_type()));
        assert_eq!(all.iter().filter(|t| t.is_orderable()).count(), 7);
        assert!(DataType::comparable(dec(12, 2), dec(14, 2)));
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
        for t in all {
            assert_eq!(
                t.physical() == PhysicalType::I64,
                matches!(
                    t.kind(),
                    TypeKind::Int64 | TypeKind::Decimal | TypeKind::Date | TypeKind::Timestamp
                )
            );
        }
    }

    #[test]
    fn aggregate_types_and_finishers() {
        assert_eq!(dec(4, 2).sum_type(), Some(dec(18, 2)));
        assert_eq!(dec(4, 2).avg_type(), Some(DataType::Float64));
        assert_eq!(DataType::Date.sum_type(), None);
        assert_eq!(DataType::Timestamp.avg_type(), None);
        assert_eq!(DataType::Int64.sum_type(), Some(DataType::Int64));
        assert_eq!(DataType::Text.avg_type(), None);
        assert_eq!(
            dec(4, 2).sum_finish(1_250),
            Ok(Value::decimal(1_250, 2).unwrap())
        );
        assert_eq!(
            dec(4, 2).sum_finish(i128::from(MAX_UNITS) + 1),
            Err(Error::NumericOverflow)
        );
        assert_eq!(
            DataType::Int64.sum_finish(i128::from(i64::MAX) + 1),
            Err(Error::NumericOverflow)
        );
        assert_eq!(DataType::Int64.sum_finish(-3), Ok(Value::Int64(-3)));
        assert!((dec(4, 2).avg_finish(1_000, 4) - 2.5).abs() < 1e-12);
        assert!((DataType::Int64.avg_finish(7, 2) - 3.5).abs() < 1e-12);
        let a = Decimal::new(5, 2).unwrap();
        assert_eq!(a.checked_add(a), Decimal::new(10, 2).ok());
        assert_eq!(a.checked_add(Decimal::new(5, 1).unwrap()), None);
        let max = Decimal::new(MAX_UNITS, 2).unwrap();
        assert_eq!(max.checked_add(a), None);
    }

    fn typed_value() -> impl Strategy<Value = (DataType, Value)> {
        prop_oneof![
            (1u8..=18, 0u8..=18, any::<i64>()).prop_map(|(p, s, u)| {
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
            prop_assert_eq!(Value::from_physical(t, v.physical()), v.clone());
            prop_assert_eq!(Value::try_from_physical(t, v.physical()), Some(v.clone()));
            prop_assert_eq!(t.parse_value(&text_of(&v)), Ok(v));
        }

        /// `try_from_physical` admits exactly the integers that are values of the type (the
        /// storage decoders' check).
        #[test]
        fn try_from_physical_checks_the_range((t, _) in typed_value(), n in any::<i64>()) {
            let got = Value::try_from_physical(t, Physical::I64(n));
            if t.physical() == PhysicalType::I64 {
                prop_assert_eq!(got.as_ref().is_some_and(|v| t.admits(v)), got.is_some());
                prop_assert!(got.is_none_or(|v| v.physical() == Physical::I64(n)));
            } else {
                prop_assert_eq!(got, None);
            }
        }

        /// Within one type the internal order is the numeric (physical) order.
        #[test]
        fn order_is_numeric((t, a) in typed_value(), b in any::<i64>()) {
            let b = match (t, &a) {
                (DataType::Decimal { precision, scale }, _) => {
                    Value::decimal(b % POW10[usize::from(precision)], scale).unwrap()
                }
                (DataType::Date, _) => Value::date_days(
                    i32::try_from(b.rem_euclid(i64::from(Date::MAX.days() - Date::MIN.days())))
                        .unwrap()
                        + Date::MIN.days(),
                )
                .unwrap(),
                (DataType::Timestamp, _) => Value::timestamp_micros(
                    b.rem_euclid(TimestampMicros::MAX.micros()),
                )
                .unwrap(),
                _ => return Ok(()),
            };
            let (Physical::I64(x), Physical::I64(y)) = (a.physical(), b.physical()) else {
                panic!("I64 types");
            };
            prop_assert_eq!(a.cmp(&b), x.cmp(&y));
            prop_assert!(a.same_type(&b));
        }

        #[test]
        fn date_civil_round_trip(days in Date::MIN.days()..=Date::MAX.days()) {
            let d = Date::from_days(days).unwrap();
            let (y, m, dd) = d.ymd();
            prop_assert_eq!(Date::from_ymd(y, m, dd), Ok(d));
            prop_assert_eq!(Date::parse(&d.to_string()), Ok(d));
        }
    }
}
