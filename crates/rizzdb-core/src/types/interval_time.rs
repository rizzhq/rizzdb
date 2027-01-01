//! Native PostgreSQL-compatible [`Interval`] and [`TimeMicros`] types (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};

use crate::error::{Error, Result};
use crate::f64_math;

use super::temporal::{MICROS_PER_DAY, civil_from_days, days_from_civil, days_in_month};
use super::{Date, TimestampMicros, invalid_value};

const MICROS_PER_SEC: i64 = 1_000_000;
const MICROS_PER_MIN: i64 = 60 * MICROS_PER_SEC;
const MICROS_PER_HOUR: i64 = 3_600 * MICROS_PER_SEC;
const SECS_PER_DAY_F64: f64 = 86_400.0;
const DAYS_PER_MONTH: i32 = 30;
const DAYS_PER_MONTH_F64: f64 = 30.0;

/// Time of day without time zone: microseconds since midnight in `0..=86_400_000_000`
/// (`00:00:00` through `24:00:00` inclusive; `docs/internals/sql-and-types.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimeMicros(pub(crate) i64);

impl TimeMicros {
    /// Minimum valid time of day (`00:00:00`).
    pub const MIN: Self = Self(0);
    /// Maximum valid time of day (`24:00:00`).
    pub const MAX: Self = Self(MICROS_PER_DAY);

    /// Builds a [`TimeMicros`] from microseconds since midnight (`0..=86_400_000_000`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::DatetimeFieldOverflow`] if outside `0..=86_400_000_000`.
    pub fn from_micros(micros: i64) -> Result<Self> {
        if (Self::MIN.0..=Self::MAX.0).contains(&micros) {
            Ok(Self(micros))
        } else {
            Err(Error::DatetimeFieldOverflow {
                message: format!("time {micros} µs out of range"),
            })
        }
    }

    #[inline]
    pub(crate) const fn from_micros_raw(micros: i64) -> Self {
        Self(micros)
    }

    /// Microseconds since midnight (`0..=86_400_000_000`).
    #[inline]
    pub const fn micros(self) -> i64 {
        self.0
    }

    /// Builds a [`TimeMicros`] from `(hour, minute, second)` matching PostgreSQL `make_time`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::DatetimeFieldOverflow`] if any field is out of range.
    pub fn from_hms_f64(hour: i32, min: i32, sec: f64) -> Result<Self> {
        if !sec.is_finite()
            || !(0..=24).contains(&hour)
            || !(0..=59).contains(&min)
            || sec < 0.0
            || sec >= 60.0
        {
            return Err(Error::DatetimeFieldOverflow {
                message: format!("time field value out of range: {hour}:{min}:{sec}"),
            });
        }
        if hour == 24 && (min != 0 || sec != 0.0) {
            return Err(Error::DatetimeFieldOverflow {
                message: format!("time field value out of range: {hour}:{min}:{sec}"),
            });
        }
        #[allow(clippy::cast_possible_truncation)]
        let sec_us = f64_math::round_ties_even(sec * 1_000_000.0) as i64;
        let total = i64::from(hour) * MICROS_PER_HOUR + i64::from(min) * MICROS_PER_MIN + sec_us;
        Self::from_micros(total)
    }

    /// Extracts `(hour, minute, second, microsecond)`.
    #[inline]
    pub const fn hms_micros(self) -> (u32, u32, u32, u32) {
        let total_secs = self.0 / MICROS_PER_SEC;
        let us = (self.0 % MICROS_PER_SEC) as u32;
        let h = (total_secs / 3600) as u32;
        let m = ((total_secs % 3600) / 60) as u32;
        let s = (total_secs % 60) as u32;
        (h, m, s, us)
    }

    /// Extracts time-of-day from a [`TimestampMicros`].
    #[inline]
    pub fn from_timestamp(ts: TimestampMicros) -> Self {
        Self(ts.micros().rem_euclid(MICROS_PER_DAY))
    }

    /// Converts this `TIME` to an [`Interval`] with zero months/days and `micros = self.0`.
    #[inline]
    pub const fn to_interval(self) -> Interval {
        Interval {
            micros: self.0,
            days: 0,
            months: 0,
        }
    }

    /// Adds an [`Interval`] to this `TIME`, ignoring months/days and wrapping modulo 24 hours.
    #[inline]
    pub fn add_interval(self, iv: Interval) -> Self {
        let day = i128::from(MICROS_PER_DAY);
        let us = (i128::from(self.0) + i128::from(iv.micros)).rem_euclid(day);
        Self(i64::try_from(us).expect("rem_euclid within 0..MICROS_PER_DAY"))
    }

    /// Subtracts an [`Interval`] from this `TIME`, ignoring months/days and wrapping modulo 24 hours.
    #[inline]
    pub fn sub_interval(self, iv: Interval) -> Self {
        let day = i128::from(MICROS_PER_DAY);
        let us = (i128::from(self.0) - i128::from(iv.micros)).rem_euclid(day);
        Self(i64::try_from(us).expect("rem_euclid within 0..MICROS_PER_DAY"))
    }

    /// Subtracts another `TIME`, returning an [`Interval`].
    #[inline]
    pub const fn sub_time(self, other: Self) -> Interval {
        Interval {
            micros: self.0 - other.0,
            days: 0,
            months: 0,
        }
    }

    /// Parses PostgreSQL `TIME` text (`HH:MM[:SS[.ffffff]] [AM|PM]`, `allballs`, compact `HHMMSS`,
    /// or `YYYY-MM-DD[T ]HH:MM[:SS[.ffffff]]`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidDatetimeFormat`] on syntax mismatch or
    /// [`Error::DatetimeFieldOverflow`] when fields are out of range.
    pub fn parse(text: &str) -> Result<Self> {
        let bad = || Error::InvalidDatetimeFormat {
            message: format!("invalid input syntax for type time: {text:?}"),
        };
        let overflow = || Error::DatetimeFieldOverflow {
            message: format!("date/time field value out of range: {text:?}"),
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(bad());
        }
        if trimmed.eq_ignore_ascii_case("allballs") {
            return Ok(Self::MIN);
        }
        // Optional leading `YYYY-MM-DD[T| ]` prefix (PG allows casting timestamp text to time).
        let time_part = if let Some((date_s, rest)) = trimmed
            .split_once('T')
            .or_else(|| trimmed.split_once('t'))
            .or_else(|| {
                // Only treat as date prefix when left side looks like YYYY-MM-DD (has '-').
                trimmed.split_once(' ').filter(|(l, _)| l.contains('-'))
            }) {
            let _ = Date::parse(date_s.trim())?;
            rest.trim()
        } else {
            trimmed
        };
        // Optional trailing AM / PM (or A.M. / P.M.).
        let (core_s, meridiem) = {
            let up = time_part.to_ascii_uppercase();
            if let Some(rest) = up.strip_suffix("AM").or_else(|| up.strip_suffix("A.M.")) {
                (time_part[..rest.len()].trim_end(), Some(false))
            } else if let Some(rest) = up.strip_suffix("PM").or_else(|| up.strip_suffix("P.M.")) {
                (time_part[..rest.len()].trim_end(), Some(true))
            } else {
                (time_part, None)
            }
        };
        // Strip optional trailing timezone offset if present on timestamp-like input (PG ignores TZ
        // when casting timestamp-with-offset text to `time without time zone`).
        let core_s = strip_optional_tz_suffix(core_s);

        let (hms, frac) = match core_s.split_once('.') {
            Some((a, b)) => (a, Some(b)),
            None => (core_s, None),
        };

        let (mut h, m, s): (u32, u32, u32) = if hms.contains(':') {
            let mut parts = hms.split(':');
            let hs = parts.next().ok_or_else(bad)?;
            let ms = parts.next().ok_or_else(bad)?;
            let ss = parts.next();
            if parts.next().is_some() {
                return Err(bad());
            }
            let parse_u32 = |p: &str, allow_1: bool| -> Result<u32> {
                let min_len = if allow_1 { 1 } else { 2 };
                if p.len() < min_len || p.len() > 2 || !p.bytes().all(|c| c.is_ascii_digit()) {
                    return Err(bad());
                }
                p.parse().map_err(|_| bad())
            };
            let h = parse_u32(hs, true)?;
            let m = parse_u32(ms, false)?;
            let s = match ss {
                Some(s_str) => parse_u32(s_str, false)?,
                None => {
                    if frac.is_some() {
                        return Err(bad());
                    }
                    0
                }
            };
            (h, m, s)
        } else if hms.len() == 6 && hms.bytes().all(|c| c.is_ascii_digit()) {
            (
                hms[0..2].parse().map_err(|_| bad())?,
                hms[2..4].parse().map_err(|_| bad())?,
                hms[4..6].parse().map_err(|_| bad())?,
            )
        } else if hms.len() == 4 && hms.bytes().all(|c| c.is_ascii_digit()) && frac.is_none() {
            (
                hms[0..2].parse().map_err(|_| bad())?,
                hms[2..4].parse().map_err(|_| bad())?,
                0,
            )
        } else {
            return Err(bad());
        };

        if let Some(is_pm) = meridiem {
            if h == 0 || h > 12 {
                return Err(overflow());
            }
            if is_pm {
                if h < 12 {
                    h += 12;
                }
            } else if h == 12 {
                h = 0;
            }
        }

        let frac_us = match frac {
            None => 0i64,
            Some(f) => parse_frac_micros(f, text)?,
        };
        if m > 59 || s > 59 || h > 24 {
            return Err(overflow());
        }
        let total = i64::from(h) * MICROS_PER_HOUR
            + i64::from(m) * MICROS_PER_MIN
            + i64::from(s) * MICROS_PER_SEC
            + frac_us;
        if total > MICROS_PER_DAY {
            return Err(overflow());
        }
        Ok(Self(total))
    }

    /// Formats `self` in PostgreSQL canonical `TIME` text form (`HH:MM:SS[.ffffff]`).
    pub fn format_pg(self) -> String {
        let (h, m, s, us) = self.hms_micros();
        if us == 0 {
            format!("{h:02}:{m:02}:{s:02}")
        } else {
            let mut frac = format!("{us:06}");
            while frac.ends_with('0') {
                frac.pop();
            }
            format!("{h:02}:{m:02}:{s:02}.{frac}")
        }
    }

    /// Evaluates `EXTRACT(field FROM time)` / `DATE_PART(field, time)` returning `f64`.
    #[allow(clippy::cast_precision_loss)]
    pub fn extract_field(self, field: &str) -> Result<f64> {
        let (h, m, s, us) = self.hms_micros();
        match field.to_ascii_lowercase().as_str() {
            "hour" | "hours" | "h" | "hr" | "hrs" => Ok(f64::from(h)),
            "minute" | "minutes" | "min" | "mins" => Ok(f64::from(m)),
            "second" | "seconds" | "sec" | "secs" => Ok(f64::from(s) + f64::from(us) / 1_000_000.0),
            "milliseconds" | "millisecond" | "msec" | "msecs" | "ms" => {
                Ok(f64::from(s) * 1_000.0 + f64::from(us) / 1_000.0)
            }
            "microseconds" | "microsecond" | "usec" | "usecs" | "us" => {
                Ok(f64::from(s) * 1_000_000.0 + f64::from(us))
            }
            "epoch" => Ok(self.0 as f64 / 1_000_000.0),
            _ => Err(Error::InvalidParameterValue {
                message: format!(
                    "time units {field:?} not recognized for type time without time zone"
                ),
            }),
        }
    }
}

impl fmt::Display for TimeMicros {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_pg())
    }
}

/// PostgreSQL-compatible 16-byte calendar + time interval (`docs/internals/sql-and-types.md`).
///
/// Equality, ordering, and hashing compare [`Self::span_micros`] (`1 month = 30 days = 720 hours`),
/// matching PostgreSQL's `interval_cmp_value`, while preserving the exact `(months, days, micros)`
/// components for calendar arithmetic, `EXTRACT`, and display.
#[derive(Clone, Copy, Debug)]
pub struct Interval {
    micros: i64,
    days: i32,
    months: i32,
}

/// Optional SQL `INTERVAL` trailing field qualifier (`YEAR`, `DAY TO SECOND`, etc.).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntervalFields {
    /// `YEAR`
    Year,
    /// `MONTH`
    Month,
    /// `DAY`
    Day,
    /// `HOUR`
    Hour,
    /// `MINUTE`
    Minute,
    /// `SECOND`
    Second,
    /// `YEAR TO MONTH`
    YearToMonth,
    /// `DAY TO HOUR`
    DayToHour,
    /// `DAY TO MINUTE`
    DayToMinute,
    /// `DAY TO SECOND`
    DayToSecond,
    /// `HOUR TO MINUTE`
    HourToMinute,
    /// `HOUR TO SECOND`
    HourToSecond,
    /// `MINUTE TO SECOND`
    MinuteToSecond,
}

impl Interval {
    /// Zero interval (`00:00:00`).
    pub const ZERO: Self = Self {
        micros: 0,
        days: 0,
        months: 0,
    };

    /// Constructs an interval from `(months, days, micros)`.
    #[inline]
    pub const fn new(months: i32, days: i32, micros: i64) -> Self {
        Self {
            micros,
            days,
            months,
        }
    }

    /// Calendar months component (`years * 12 + months`).
    #[inline]
    pub const fn months(self) -> i32 {
        self.months
    }

    /// Calendar days component.
    #[inline]
    pub const fn days(self) -> i32 {
        self.days
    }

    /// Time-of-day microseconds component.
    #[inline]
    pub const fn micros(self) -> i64 {
        self.micros
    }

    /// Exact component-wise equality (distinguishes `'1 day'` from `'24 hours'`).
    #[inline]
    pub const fn exact_eq(self, other: Self) -> bool {
        self.months == other.months && self.days == other.days && self.micros == other.micros
    }

    /// Minimum linear span (`Interval::new(i32::MIN, i32::MIN, i64::MIN).span_micros()`).
    pub const MIN_SPAN: i128 = Self::new(i32::MIN, i32::MIN, i64::MIN).span_micros();

    /// Maximum linear span (`Interval::new(i32::MAX, i32::MAX, i64::MAX).span_micros()`).
    pub const MAX_SPAN: i128 = Self::new(i32::MAX, i32::MAX, i64::MAX).span_micros();

    /// Linear comparison span in microseconds (`1 month = 30 days = 720 hours`), matching
    /// PostgreSQL's `interval_cmp_value`. Never overflows `i128`.
    #[inline]
    pub const fn span_micros(self) -> i128 {
        let total_days = (self.months as i64) * 30 + (self.days as i64);
        (self.micros as i128) + (total_days as i128) * (MICROS_PER_DAY as i128)
    }

    /// Reconstructs an [`Interval`] losslessly and canonically from its linear comparison `span`
    /// and its `(months, days)` lossless trailer (`docs/internals/sql-and-types.md`).
    ///
    /// Returns `None` if the implied `micros = span - (months * 30 + days) * 86_400_000_000`
    /// overflows `i64`. Every valid `Interval` round-trips with [`Self::exact_eq`], and every
    /// `(span, months, days)` that decodes re-encodes to the identical `(span, months, days)`.
    #[inline]
    pub const fn from_span_and_months_days(span: i128, months: i32, days: i32) -> Option<Self> {
        let total_days = (months as i64) * 30 + (days as i64);
        let day_micros = (total_days as i128) * (MICROS_PER_DAY as i128);
        let Some(rem) = span.checked_sub(day_micros) else {
            return None;
        };
        if rem < (i64::MIN as i128) || rem > (i64::MAX as i128) {
            return None;
        }
        Some(Self {
            micros: rem as i64,
            days,
            months,
        })
    }

    /// Decodes a bare linear `span` (without a `(months, days)` trailer, e.g. an index range
    /// prefix bound for `EXPLAIN`) into a canonical [`Interval`] satisfying
    /// `iv.span_micros() == span`.
    ///
    /// Total across `Self::MIN_SPAN..=Self::MAX_SPAN`; returns `None` outside that domain.
    #[inline]
    pub const fn from_span_micros_canonical(span: i128) -> Option<Self> {
        if span < Self::MIN_SPAN || span > Self::MAX_SPAN {
            return None;
        }
        const MICROS_PER_MONTH: i128 = 30 * (MICROS_PER_DAY as i128);
        let raw_months = span / MICROS_PER_MONTH;
        let months = if raw_months < (i32::MIN as i128) {
            i32::MIN
        } else if raw_months > (i32::MAX as i128) {
            i32::MAX
        } else {
            raw_months as i32
        };
        let rem_after_months = span - (months as i128) * MICROS_PER_MONTH;
        let raw_days = rem_after_months / (MICROS_PER_DAY as i128);
        let days = if raw_days < (i32::MIN as i128) {
            i32::MIN
        } else if raw_days > (i32::MAX as i128) {
            i32::MAX
        } else {
            raw_days as i32
        };
        let rem_micros = rem_after_months - (days as i128) * (MICROS_PER_DAY as i128);
        if rem_micros < (i64::MIN as i128) || rem_micros > (i64::MAX as i128) {
            return None;
        }
        Some(Self {
            micros: rem_micros as i64,
            days,
            months,
        })
    }

    /// Encodes `self` into 16 little-endian bytes (`micros | days | months`) for internal storage.
    #[inline]
    pub fn to_le_bytes(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..8].copy_from_slice(&self.micros.to_le_bytes());
        out[8..12].copy_from_slice(&self.days.to_le_bytes());
        out[12..16].copy_from_slice(&self.months.to_le_bytes());
        out
    }

    /// Decodes `self` from 16 little-endian bytes (`micros | days | months`).
    #[inline]
    pub fn from_le_bytes(b: [u8; 16]) -> Self {
        let micros = i64::from_le_bytes(b[0..8].try_into().expect("8"));
        let days = i32::from_le_bytes(b[8..12].try_into().expect("4"));
        let months = i32::from_le_bytes(b[12..16].try_into().expect("4"));
        Self {
            micros,
            days,
            months,
        }
    }

    /// Encodes `self` in PostgreSQL v3 binary wire format (`i64 BE time | i32 BE day | i32 BE month`).
    #[inline]
    pub fn to_pg_binary(self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..8].copy_from_slice(&self.micros.to_be_bytes());
        out[8..12].copy_from_slice(&self.days.to_be_bytes());
        out[12..16].copy_from_slice(&self.months.to_be_bytes());
        out
    }

    /// Decodes `self` from PostgreSQL v3 binary wire format (`i64 BE time | i32 BE day | i32 BE month`).
    #[inline]
    pub fn from_pg_binary(b: [u8; 16]) -> Self {
        let micros = i64::from_be_bytes(b[0..8].try_into().expect("8"));
        let days = i32::from_be_bytes(b[8..12].try_into().expect("4"));
        let months = i32::from_be_bytes(b[12..16].try_into().expect("4"));
        Self {
            micros,
            days,
            months,
        }
    }

    /// Negates all three components with overflow checks.
    pub fn checked_neg(self) -> Result<Self> {
        let months = self.months.checked_neg().ok_or_else(interval_overflow)?;
        let days = self.days.checked_neg().ok_or_else(interval_overflow)?;
        let micros = self.micros.checked_neg().ok_or_else(interval_overflow)?;
        Ok(Self {
            micros,
            days,
            months,
        })
    }

    /// Component-wise addition with overflow checks.
    pub fn checked_add(self, rhs: Self) -> Result<Self> {
        let months = self
            .months
            .checked_add(rhs.months)
            .ok_or_else(interval_overflow)?;
        let days = self
            .days
            .checked_add(rhs.days)
            .ok_or_else(interval_overflow)?;
        let micros = self
            .micros
            .checked_add(rhs.micros)
            .ok_or_else(interval_overflow)?;
        Ok(Self {
            micros,
            days,
            months,
        })
    }

    /// Component-wise subtraction with overflow checks.
    pub fn checked_sub(self, rhs: Self) -> Result<Self> {
        let months = self
            .months
            .checked_sub(rhs.months)
            .ok_or_else(interval_overflow)?;
        let days = self
            .days
            .checked_sub(rhs.days)
            .ok_or_else(interval_overflow)?;
        let micros = self
            .micros
            .checked_sub(rhs.micros)
            .ok_or_else(interval_overflow)?;
        Ok(Self {
            micros,
            days,
            months,
        })
    }

    /// Multiplies `self` by a `f64` scalar, cascading fractional months -> days -> microseconds
    /// matching PostgreSQL `interval_mul`.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    pub fn checked_mul_f64(self, factor: f64) -> Result<Self> {
        if !factor.is_finite() {
            return Err(interval_overflow());
        }
        let month_d = f64::from(self.months) * factor;
        let months = f64_to_i32_trunc(month_d)?;
        let day_d = f64::from(self.days) * factor;
        let mut days = f64_to_i32_trunc(day_d)?;

        let month_rem_days = ts_round((month_d - f64::from(months)) * DAYS_PER_MONTH_F64);
        let month_rem_whole = f64_to_i32_trunc(month_rem_days)?;
        let mut sec_rem = ts_round(
            (day_d - f64::from(days) + month_rem_days - f64::from(month_rem_whole))
                * SECS_PER_DAY_F64,
        );
        if f64_abs(sec_rem) >= SECS_PER_DAY_F64 {
            let extra_days = f64_to_i32_trunc(sec_rem / SECS_PER_DAY_F64)?;
            days = days.checked_add(extra_days).ok_or_else(interval_overflow)?;
            sec_rem -= f64::from(extra_days) * SECS_PER_DAY_F64;
        }
        days = days
            .checked_add(month_rem_whole)
            .ok_or_else(interval_overflow)?;
        let time_d = f64_math::round_ties_even(self.micros as f64 * factor + sec_rem * 1_000_000.0);
        let micros = f64_to_i64_trunc(time_d)?;
        Ok(Self {
            micros,
            days,
            months,
        })
    }

    /// Divides `self` by a `f64` scalar, cascading fractional months -> days -> microseconds
    /// matching PostgreSQL `interval_div`.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    pub fn checked_div_f64(self, factor: f64) -> Result<Self> {
        if factor == 0.0 {
            return Err(Error::DivisionByZero);
        }
        if factor.is_nan() {
            return Err(interval_overflow());
        }
        if factor.is_infinite() {
            return Ok(Self::ZERO);
        }
        let month_d = f64::from(self.months) / factor;
        let months = f64_to_i32_trunc(month_d)?;
        let day_d = f64::from(self.days) / factor;
        let mut days = f64_to_i32_trunc(day_d)?;

        let month_rem_days = ts_round((month_d - f64::from(months)) * DAYS_PER_MONTH_F64);
        let month_rem_whole = f64_to_i32_trunc(month_rem_days)?;
        let mut sec_rem = ts_round(
            (day_d - f64::from(days) + month_rem_days - f64::from(month_rem_whole))
                * SECS_PER_DAY_F64,
        );
        if f64_abs(sec_rem) >= SECS_PER_DAY_F64 {
            let extra_days = f64_to_i32_trunc(sec_rem / SECS_PER_DAY_F64)?;
            days = days.checked_add(extra_days).ok_or_else(interval_overflow)?;
            sec_rem -= f64::from(extra_days) * SECS_PER_DAY_F64;
        }
        days = days
            .checked_add(month_rem_whole)
            .ok_or_else(interval_overflow)?;
        let time_d = f64_math::round_ties_even(self.micros as f64 / factor + sec_rem * 1_000_000.0);
        let micros = f64_to_i64_trunc(time_d)?;
        Ok(Self {
            micros,
            days,
            months,
        })
    }

    /// PostgreSQL `justify_hours`: shifts multiples of 24h from `micros` into `days` and aligns
    /// signs between `days` and `micros`.
    pub fn justify_hours(self) -> Result<Self> {
        let whole_days = self.micros / MICROS_PER_DAY;
        let mut micros = self.micros - whole_days * MICROS_PER_DAY;
        let whole_days_i32 = i32::try_from(whole_days).map_err(|_| interval_overflow())?;
        let mut days = self
            .days
            .checked_add(whole_days_i32)
            .ok_or_else(interval_overflow)?;
        if days > 0 && micros < 0 {
            micros += MICROS_PER_DAY;
            days -= 1;
        } else if days < 0 && micros > 0 {
            micros -= MICROS_PER_DAY;
            days += 1;
        }
        Ok(Self {
            micros,
            days,
            months: self.months,
        })
    }

    /// PostgreSQL `justify_days`: shifts multiples of 30 days from `days` into `months` and aligns
    /// signs between `months` and `days`.
    pub fn justify_days(self) -> Result<Self> {
        let whole_months = self.days / DAYS_PER_MONTH;
        let mut days = self.days - whole_months * DAYS_PER_MONTH;
        let mut months = self
            .months
            .checked_add(whole_months)
            .ok_or_else(interval_overflow)?;
        if months > 0 && days < 0 {
            days += DAYS_PER_MONTH;
            months -= 1;
        } else if months < 0 && days > 0 {
            days -= DAYS_PER_MONTH;
            months += 1;
        }
        Ok(Self {
            micros: self.micros,
            days,
            months,
        })
    }

    /// PostgreSQL `justify_interval`: justifies both hours and days and aligns all three signs.
    pub fn justify_interval(self) -> Result<Self> {
        let mut months = self.months;
        let mut days = self.days;
        let mut micros = self.micros;

        if (days > 0 && micros > 0) || (days < 0 && micros < 0) {
            let wm = days / DAYS_PER_MONTH;
            days -= wm * DAYS_PER_MONTH;
            months = months.checked_add(wm).ok_or_else(interval_overflow)?;
        }
        let wd = micros / MICROS_PER_DAY;
        micros -= wd * MICROS_PER_DAY;
        days += i32::try_from(wd).map_err(|_| interval_overflow())?;

        let wm = days / DAYS_PER_MONTH;
        days -= wm * DAYS_PER_MONTH;
        months = months.checked_add(wm).ok_or_else(interval_overflow)?;

        if months > 0 && (days < 0 || (days == 0 && micros < 0)) {
            days += DAYS_PER_MONTH;
            months -= 1;
        } else if months < 0 && (days > 0 || (days == 0 && micros > 0)) {
            days -= DAYS_PER_MONTH;
            months += 1;
        }
        if days > 0 && micros < 0 {
            micros += MICROS_PER_DAY;
            days -= 1;
        } else if days < 0 && micros > 0 {
            micros -= MICROS_PER_DAY;
            days += 1;
        }
        Ok(Self {
            micros,
            days,
            months,
        })
    }

    /// Builds an [`Interval`] from PostgreSQL `make_interval(years, months, weeks, days, hours, mins, secs)`.
    #[allow(clippy::cast_possible_truncation)]
    pub fn make(
        years: i32,
        months: i32,
        weeks: i32,
        days: i32,
        hours: i32,
        mins: i32,
        secs: f64,
    ) -> Result<Self> {
        if !secs.is_finite() {
            return Err(interval_overflow());
        }
        let total_months = years
            .checked_mul(12)
            .and_then(|y| y.checked_add(months))
            .ok_or_else(interval_overflow)?;
        let total_days = weeks
            .checked_mul(7)
            .and_then(|w| w.checked_add(days))
            .ok_or_else(interval_overflow)?;
        let sec_us = f64_to_i64_trunc(f64_math::round_ties_even(secs * 1_000_000.0))?;
        let total_micros = i128::from(hours) * i128::from(MICROS_PER_HOUR)
            + i128::from(mins) * i128::from(MICROS_PER_MIN)
            + i128::from(sec_us);
        let micros = i64::try_from(total_micros).map_err(|_| interval_overflow())?;
        Ok(Self {
            micros,
            days: total_days,
            months: total_months,
        })
    }

    /// Adds `self` to a [`TimestampMicros`] using calendar month/day addition (clamping end-of-month
    /// days just like PostgreSQL `timestamp_pl_interval`).
    pub fn add_to_timestamp(self, ts: TimestampMicros) -> Result<TimestampMicros> {
        let mut us = ts.micros();
        if self.months != 0 {
            let day_num = us.div_euclid(MICROS_PER_DAY);
            let time_of_day = us.rem_euclid(MICROS_PER_DAY);
            let (y, m, d) = civil_from_days(day_num);
            let total_m = y * 12 + i64::from(m - 1) + i64::from(self.months);
            let new_y = total_m.div_euclid(12);
            let new_m = u32::try_from(total_m.rem_euclid(12) + 1).expect("1..=12");
            let max_d = days_in_month(new_y, new_m);
            let new_d = d.min(max_d);
            let new_days = days_from_civil(new_y, i64::from(new_m), i64::from(new_d));
            us = new_days
                .checked_mul(MICROS_PER_DAY)
                .and_then(|v| v.checked_add(time_of_day))
                .ok_or_else(timestamp_overflow)?;
        }
        if self.days != 0 {
            let delta = i64::from(self.days)
                .checked_mul(MICROS_PER_DAY)
                .ok_or_else(timestamp_overflow)?;
            us = us.checked_add(delta).ok_or_else(timestamp_overflow)?;
        }
        us = us.checked_add(self.micros).ok_or_else(timestamp_overflow)?;
        TimestampMicros::from_micros(us)
    }

    /// Subtracts `self` from a [`TimestampMicros`].
    pub fn sub_from_timestamp(self, ts: TimestampMicros) -> Result<TimestampMicros> {
        self.checked_neg()?.add_to_timestamp(ts)
    }

    /// PostgreSQL `timestamp_mi`: `lhs - rhs` with `justify_hours`.
    pub fn between_timestamps(lhs: TimestampMicros, rhs: TimestampMicros) -> Result<Self> {
        let diff = lhs
            .micros()
            .checked_sub(rhs.micros())
            .ok_or_else(interval_overflow)?;
        Self::new(0, 0, diff).justify_hours()
    }

    /// PostgreSQL-compatible `date_bin(stride, source, origin)` for `Timestamp` / `Timestamptz`.
    pub fn date_bin(
        self,
        source: TimestampMicros,
        origin: TimestampMicros,
    ) -> Result<TimestampMicros> {
        if self.months != 0 {
            return Err(Error::Unsupported {
                message: "timestamps cannot be binned into intervals containing months or years"
                    .to_owned(),
            });
        }
        let stride_us = i64::from(self.days)
            .checked_mul(MICROS_PER_DAY)
            .and_then(|d| d.checked_add(self.micros))
            .ok_or_else(interval_overflow)?;
        if stride_us <= 0 {
            return Err(Error::DatetimeFieldOverflow {
                message: "stride must be greater than zero".to_owned(),
            });
        }
        let tm_diff = source
            .micros()
            .checked_sub(origin.micros())
            .ok_or_else(interval_overflow)?;
        let tm_modulo = tm_diff % stride_us;
        let tm_delta = tm_diff - tm_modulo;
        let mut result = origin.micros() + tm_delta;
        if tm_modulo < 0 {
            result = result
                .checked_sub(stride_us)
                .ok_or_else(timestamp_overflow)?;
        }
        TimestampMicros::from_micros(result)
    }

    /// Truncates `self` to the requested unit (`DATE_TRUNC(field, interval)`).
    pub fn date_trunc(self, field: &str) -> Result<Self> {
        let years = self.months / 12;
        match field.to_ascii_lowercase().as_str() {
            "millennium" | "millennia" | "mil" | "mils" => {
                Ok(Self::new((years / 1000) * 12_000, 0, 0))
            }
            "century" | "centuries" | "cent" | "c" => Ok(Self::new((years / 100) * 1_200, 0, 0)),
            "decade" | "decades" | "dec" => Ok(Self::new((years / 10) * 120, 0, 0)),
            "year" | "years" | "yr" | "yrs" | "y" => Ok(Self::new(years * 12, 0, 0)),
            "quarter" | "quarters" | "qtr" => Ok(Self::new((self.months / 3) * 3, 0, 0)),
            "month" | "months" | "mon" | "mons" => Ok(Self::new(self.months, 0, 0)),
            "day" | "days" | "d" => Ok(Self::new(self.months, self.days, 0)),
            "hour" | "hours" | "hr" | "hrs" | "h" => Ok(Self::new(
                self.months,
                self.days,
                (self.micros / MICROS_PER_HOUR) * MICROS_PER_HOUR,
            )),
            "minute" | "minutes" | "min" | "mins" => Ok(Self::new(
                self.months,
                self.days,
                (self.micros / MICROS_PER_MIN) * MICROS_PER_MIN,
            )),
            "second" | "seconds" | "sec" | "secs" => Ok(Self::new(
                self.months,
                self.days,
                (self.micros / MICROS_PER_SEC) * MICROS_PER_SEC,
            )),
            "milliseconds" | "millisecond" | "msec" | "msecs" | "ms" => Ok(Self::new(
                self.months,
                self.days,
                (self.micros / 1_000) * 1_000,
            )),
            "microseconds" | "microsecond" | "usec" | "usecs" | "us" => Ok(self),
            "week" | "weeks" | "w" => Err(Error::Unsupported {
                message: "interval units \"week\" not supported".to_owned(),
            }),
            _ => Err(Error::InvalidParameterValue {
                message: format!("interval units {field:?} not recognized"),
            }),
        }
    }

    /// Evaluates `EXTRACT(field FROM interval)` / `DATE_PART(field, interval)` returning `f64`.
    #[allow(clippy::cast_precision_loss)]
    pub fn extract_field(self, field: &str) -> Result<f64> {
        let years = self.months / 12;
        let mons = self.months % 12;
        let hours = self.micros / MICROS_PER_HOUR;
        let rem_h = self.micros - hours * MICROS_PER_HOUR;
        let mins = rem_h / MICROS_PER_MIN;
        let rem_m = rem_h - mins * MICROS_PER_MIN;
        let secs = rem_m / MICROS_PER_SEC;
        let us = rem_m - secs * MICROS_PER_SEC;
        match field.to_ascii_lowercase().as_str() {
            "millennium" | "millennia" | "mil" | "mils" => Ok(f64::from(years / 1000)),
            "century" | "centuries" | "cent" | "c" => Ok(f64::from(years / 100)),
            "decade" | "decades" | "dec" => Ok(f64::from(years / 10)),
            "year" | "years" | "yr" | "yrs" | "y" => Ok(f64::from(years)),
            "quarter" | "quarters" | "qtr" => Ok(f64::from(mons / 3 + 1)),
            "month" | "months" | "mon" | "mons" => Ok(f64::from(mons)),
            "day" | "days" | "d" => Ok(f64::from(self.days)),
            "hour" | "hours" | "hr" | "hrs" | "h" => Ok(hours as f64),
            "minute" | "minutes" | "min" | "mins" => Ok(mins as f64),
            "second" | "seconds" | "sec" | "secs" => Ok(secs as f64 + us as f64 / 1_000_000.0),
            "milliseconds" | "millisecond" | "msec" | "msecs" | "ms" => {
                Ok(secs as f64 * 1_000.0 + us as f64 / 1_000.0)
            }
            "microseconds" | "microsecond" | "usec" | "usecs" | "us" => {
                Ok(secs as f64 * 1_000_000.0 + us as f64)
            }
            // PG `interval_part` epoch uses 365.25 days/year (31_557_600 s/year) + 30 days/month.
            "epoch" => {
                let y_secs = f64::from(years) * 31_557_600.0;
                let m_secs = f64::from(mons) * 2_592_000.0;
                let d_secs = f64::from(self.days) * SECS_PER_DAY_F64;
                let t_secs = self.micros as f64 / 1_000_000.0;
                Ok(y_secs + m_secs + d_secs + t_secs)
            }
            _ => Err(Error::InvalidParameterValue {
                message: format!("interval units {field:?} not recognized"),
            }),
        }
    }

    /// Formats `self` in PostgreSQL `IntervalStyle = postgres` (`EncodeInterval` in `datetime.c`).
    pub fn format_pg(self) -> String {
        let mut out = String::new();
        let mut is_zero = true;
        let mut is_before = false;

        let push_part =
            |out: &mut String, val: i64, unit: &str, is_zero: &mut bool, is_before: &mut bool| {
                if val == 0 {
                    return;
                }
                if !*is_zero {
                    out.push(' ');
                }
                if *is_before && val > 0 {
                    out.push('+');
                }
                out.push_str(&val.to_string());
                out.push(' ');
                out.push_str(unit);
                if val != 1 {
                    out.push('s');
                }
                *is_before = val < 0;
                *is_zero = false;
            };

        let years = i64::from(self.months / 12);
        let mons = i64::from(self.months % 12);
        let days = i64::from(self.days);
        push_part(&mut out, years, "year", &mut is_zero, &mut is_before);
        push_part(&mut out, mons, "mon", &mut is_zero, &mut is_before);
        push_part(&mut out, days, "day", &mut is_zero, &mut is_before);

        if is_zero || self.micros != 0 {
            if !is_zero {
                out.push(' ');
            }
            let minus = self.micros < 0;
            if minus {
                out.push('-');
            } else if is_before {
                out.push('+');
            }
            let abs_us = self.micros.unsigned_abs();
            let total_secs = abs_us / 1_000_000;
            let frac_us = abs_us % 1_000_000;
            let hours = total_secs / 3600;
            let mins = (total_secs % 3600) / 60;
            let secs = total_secs % 60;
            out.push_str(&format!("{hours:02}:{mins:02}:{secs:02}"));
            if frac_us != 0 {
                let mut frac = format!("{frac_us:06}");
                while frac.ends_with('0') {
                    frac.pop();
                }
                out.push('.');
                out.push_str(&frac);
            }
        }
        out
    }

    /// Parses PostgreSQL interval text (PostgreSQL verbose, SQL standard, and ISO-8601 formats).
    pub fn parse(text: &str) -> Result<Self> {
        Self::parse_with_fields(text, None)
    }

    /// Parses PostgreSQL interval text with an optional SQL field qualifier (`INTERVAL '5' DAY`,
    /// `INTERVAL '1-2' YEAR TO MONTH`, etc.).
    pub fn parse_with_fields(text: &str, fields: Option<IntervalFields>) -> Result<Self> {
        let s = text.trim();
        if s.is_empty() {
            return Err(bad_interval(text));
        }
        let iv = if starts_with_iso_p(s) {
            parse_iso8601_interval(s, text)?
        } else {
            parse_pg_interval(s, text, fields)?
        };
        Ok(apply_interval_fields(iv, fields))
    }
}

impl PartialEq for Interval {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.span_micros() == other.span_micros()
    }
}

impl Eq for Interval {}

impl PartialOrd for Interval {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Interval {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.span_micros().cmp(&other.span_micros())
    }
}

impl Hash for Interval {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.span_micros().hash(state);
    }
}

impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format_pg())
    }
}

#[inline]
fn f64_abs(x: f64) -> f64 {
    f64::from_bits(x.to_bits() & !(1u64 << 63))
}

#[inline]
fn ts_round(x: f64) -> f64 {
    f64_math::round_ties_even(x * 1_000_000.0) / 1_000_000.0
}

#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn f64_to_i32_trunc(x: f64) -> Result<i32> {
    if !x.is_finite() || x < f64::from(i32::MIN) || x > f64::from(i32::MAX) {
        return Err(interval_overflow());
    }
    Ok(x as i32)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn f64_to_i64_trunc(x: f64) -> Result<i64> {
    // `i64::MAX as f64` rounds up to 2^63, so reject `>= 2^63` or `< -2^63`.
    const MIN_I64_F64: f64 = -9_223_372_036_854_775_808.0;
    const MAX_I64_EXCL_F64: f64 = 9_223_372_036_854_775_808.0;
    if !x.is_finite() || !(MIN_I64_F64..MAX_I64_EXCL_F64).contains(&x) {
        return Err(interval_overflow());
    }
    Ok(x as i64)
}

fn bad_interval(text: &str) -> Error {
    Error::InvalidDatetimeFormat {
        message: format!("invalid input syntax for type interval: {text:?}"),
    }
}

fn interval_overflow() -> Error {
    Error::DatetimeFieldOverflow {
        message: "interval out of range".to_owned(),
    }
}

fn timestamp_overflow() -> Error {
    Error::DatetimeFieldOverflow {
        message: "timestamp out of range".to_owned(),
    }
}

/// Parses a fractional-second digit string (`"5"` -> `500_000`, `"1234567"` -> rounded `123_457`).
fn parse_frac_micros(frac: &str, raw: &str) -> Result<i64> {
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::InvalidDatetimeFormat {
            message: format!("invalid input syntax for fractional seconds: {raw:?}"),
        });
    }
    let bytes = frac.as_bytes();
    let mut us: i64 = 0;
    for i in 0..6 {
        let d = if i < bytes.len() {
            i64::from(bytes[i] - b'0')
        } else {
            0
        };
        us = us * 10 + d;
    }
    if bytes.len() > 6 && bytes[6] >= b'5' {
        us += 1;
    }
    Ok(us)
}

/// Strips optional trailing timezone suffix (`Z`, `+HH`, `+HH:MM`, `-HHMM`, etc.) from a time string.
fn strip_optional_tz_suffix(s: &str) -> &str {
    if let Some(rest) = s.strip_suffix('Z').or_else(|| s.strip_suffix('z')) {
        return rest.trim_end();
    }
    // Look for trailing `+` or `-` after the first 4 chars (HH:MM).
    if let Some(pos) = s.rfind(['+', '-'])
        && pos >= 4
    {
        let tz = &s[pos + 1..];
        let valid_tz = matches!(tz.len(), 2 | 4 | 5 | 6 | 8)
            && tz.bytes().all(|b| b.is_ascii_digit() || b == b':');
        if valid_tz {
            return s[..pos].trim_end();
        }
    }
    s
}

fn starts_with_iso_p(s: &str) -> bool {
    let b = s.as_bytes();
    matches!(b.first(), Some(b'P' | b'p'))
        || (matches!(b.first(), Some(b'+' | b'-')) && matches!(b.get(1), Some(b'P' | b'p')))
}

/// Accumulator with overflow checks for interval parsing.
#[derive(Default)]
struct IvAcc {
    months: i128,
    days: i128,
    micros: i128,
}

impl IvAcc {
    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    fn add_scaled(&mut self, value: f64, unit: UnitKind, raw: &str) -> Result<()> {
        if !value.is_finite() {
            return Err(interval_overflow());
        }
        let whole = f64_math::trunc(value);
        let frac = value - whole;
        match unit {
            UnitKind::Months(mult) => {
                let total_m = value * f64::from(mult);
                let wm = f64_math::trunc(total_m);
                let fm = total_m - wm;
                self.months += f64_to_i64_trunc(wm).map(i128::from)?;
                if fm != 0.0 {
                    let rem_days = ts_round(fm * DAYS_PER_MONTH_F64);
                    let wd = f64_math::trunc(rem_days);
                    let fd = rem_days - wd;
                    self.days += f64_to_i64_trunc(wd).map(i128::from)?;
                    if fd != 0.0 {
                        let rem_us = f64_math::round_ties_even(fd * MICROS_PER_DAY as f64);
                        self.micros += f64_to_i64_trunc(rem_us).map(i128::from)?;
                    }
                }
            }
            UnitKind::Days(mult) => {
                let total_d = value * f64::from(mult);
                let wd = f64_math::trunc(total_d);
                let fd = total_d - wd;
                self.days += f64_to_i64_trunc(wd).map(i128::from)?;
                if fd != 0.0 {
                    let rem_us = f64_math::round_ties_even(fd * MICROS_PER_DAY as f64);
                    self.micros += f64_to_i64_trunc(rem_us).map(i128::from)?;
                }
            }
            UnitKind::Micros(mult) => {
                let whole_us = i128::from(f64_to_i64_trunc(whole)?)
                    .checked_mul(i128::from(mult))
                    .ok_or_else(interval_overflow)?;
                let frac_us = f64_to_i64_trunc(f64_math::round_ties_even(frac * mult as f64))?;
                self.micros = self
                    .micros
                    .checked_add(whole_us)
                    .and_then(|v| v.checked_add(i128::from(frac_us)))
                    .ok_or_else(interval_overflow)?;
            }
        }
        let _ = raw;
        Ok(())
    }

    fn finish(self, negate: bool) -> Result<Interval> {
        let sign = if negate { -1i128 } else { 1i128 };
        let months = i32::try_from(self.months * sign).map_err(|_| interval_overflow())?;
        let days = i32::try_from(self.days * sign).map_err(|_| interval_overflow())?;
        let micros = i64::try_from(self.micros * sign).map_err(|_| interval_overflow())?;
        Ok(Interval {
            micros,
            days,
            months,
        })
    }
}

#[derive(Clone, Copy)]
enum UnitKind {
    Months(i32),
    Days(i32),
    Micros(i64),
}

fn resolve_pg_unit(unit: &str) -> Option<UnitKind> {
    match unit.to_ascii_lowercase().as_str() {
        "millennium" | "millennia" | "mil" | "mils" => Some(UnitKind::Months(12_000)),
        "century" | "centuries" | "cent" | "c" => Some(UnitKind::Months(1_200)),
        "decade" | "decades" | "dec" => Some(UnitKind::Months(120)),
        "year" | "years" | "yr" | "yrs" | "y" => Some(UnitKind::Months(12)),
        "month" | "months" | "mon" | "mons" => Some(UnitKind::Months(1)),
        "week" | "weeks" | "w" => Some(UnitKind::Days(7)),
        "day" | "days" | "d" => Some(UnitKind::Days(1)),
        "hour" | "hours" | "hr" | "hrs" | "h" => Some(UnitKind::Micros(MICROS_PER_HOUR)),
        "minute" | "minutes" | "min" | "mins" | "m" => Some(UnitKind::Micros(MICROS_PER_MIN)),
        "second" | "seconds" | "sec" | "secs" | "s" => Some(UnitKind::Micros(MICROS_PER_SEC)),
        "millisecond" | "milliseconds" | "msec" | "msecs" | "ms" => Some(UnitKind::Micros(1_000)),
        "microsecond" | "microseconds" | "usec" | "usecs" | "us" => Some(UnitKind::Micros(1)),
        _ => None,
    }
}

fn default_unit_for_fields(fields: Option<IntervalFields>) -> UnitKind {
    match fields {
        Some(IntervalFields::Year) => UnitKind::Months(12),
        Some(IntervalFields::Month | IntervalFields::YearToMonth) => UnitKind::Months(1),
        Some(IntervalFields::Day) => UnitKind::Days(1),
        Some(IntervalFields::Hour | IntervalFields::DayToHour) => UnitKind::Micros(MICROS_PER_HOUR),
        Some(
            IntervalFields::Minute | IntervalFields::DayToMinute | IntervalFields::HourToMinute,
        ) => UnitKind::Micros(MICROS_PER_MIN),
        None
        | Some(
            IntervalFields::Second
            | IntervalFields::DayToSecond
            | IntervalFields::HourToSecond
            | IntervalFields::MinuteToSecond,
        ) => UnitKind::Micros(MICROS_PER_SEC),
    }
}

/// Applies SQL `INTERVAL ... <fields>` truncation (e.g. `YEAR TO MONTH` zeroes days/micros).
fn apply_interval_fields(iv: Interval, fields: Option<IntervalFields>) -> Interval {
    match fields {
        None
        | Some(
            IntervalFields::Second
            | IntervalFields::DayToSecond
            | IntervalFields::HourToSecond
            | IntervalFields::MinuteToSecond,
        ) => iv,
        Some(IntervalFields::Year) => Interval::new((iv.months / 12) * 12, 0, 0),
        Some(IntervalFields::Month | IntervalFields::YearToMonth) => Interval::new(iv.months, 0, 0),
        Some(IntervalFields::Day) => Interval::new(iv.months, iv.days, 0),
        Some(IntervalFields::Hour | IntervalFields::DayToHour) => Interval::new(
            iv.months,
            iv.days,
            (iv.micros / MICROS_PER_HOUR) * MICROS_PER_HOUR,
        ),
        Some(
            IntervalFields::Minute | IntervalFields::DayToMinute | IntervalFields::HourToMinute,
        ) => Interval::new(
            iv.months,
            iv.days,
            (iv.micros / MICROS_PER_MIN) * MICROS_PER_MIN,
        ),
    }
}

fn parse_iso8601_interval(s: &str, raw: &str) -> Result<Interval> {
    let mut rest = s;
    let mut overall_neg = false;
    if let Some(r) = rest.strip_prefix('-') {
        overall_neg = true;
        rest = r;
    } else if let Some(r) = rest.strip_prefix('+') {
        rest = r;
    }
    let rest = rest
        .strip_prefix('P')
        .or_else(|| rest.strip_prefix('p'))
        .ok_or_else(|| bad_interval(raw))?;
    if rest.is_empty() {
        return Err(bad_interval(raw));
    }
    // Check ISO-8601 alternative format `PYYYY-MM-DDTHH:MM:SS`
    if rest.contains('-') && rest.contains(':') {
        let (date_part, time_part) = rest
            .split_once('T')
            .or_else(|| rest.split_once('t'))
            .ok_or_else(|| bad_interval(raw))?;
        let mut dp = date_part.split('-');
        let y: i32 = dp
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| bad_interval(raw))?;
        let m: i32 = dp
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| bad_interval(raw))?;
        let d: i32 = dp
            .next()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| bad_interval(raw))?;
        if dp.next().is_some() {
            return Err(bad_interval(raw));
        }
        let us = parse_hms_micros(time_part, raw, false)?;
        let acc = IvAcc {
            months: i128::from(y) * 12 + i128::from(m),
            days: i128::from(d),
            micros: us,
        };
        return acc.finish(overall_neg);
    }

    let mut acc = IvAcc::default();
    let mut in_time = false;
    let mut seen_any = false;
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'T' | b't') {
            if in_time {
                return Err(bad_interval(raw));
            }
            in_time = true;
            i += 1;
            continue;
        }
        let start = i;
        if matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let num_start = i;
        let mut seen_dot = false;
        while i < bytes.len() {
            if bytes[i].is_ascii_digit() {
                i += 1;
            } else if matches!(bytes[i], b'.' | b',') && !seen_dot {
                seen_dot = true;
                i += 1;
            } else {
                break;
            }
        }
        if i == num_start || i >= bytes.len() {
            return Err(bad_interval(raw));
        }
        let num_str = &rest[start..i];
        let num_clean = if num_str.contains(',') {
            num_str.replace(',', ".")
        } else {
            num_str.to_owned()
        };
        let val: f64 = num_clean.parse().map_err(|_| bad_interval(raw))?;
        let desig = bytes[i].to_ascii_uppercase();
        i += 1;
        let unit = match (in_time, desig) {
            (false, b'Y') => UnitKind::Months(12),
            (false, b'M') => UnitKind::Months(1),
            (false, b'W') => UnitKind::Days(7),
            (false, b'D') => UnitKind::Days(1),
            (true, b'H') => UnitKind::Micros(MICROS_PER_HOUR),
            (true, b'M') => UnitKind::Micros(MICROS_PER_MIN),
            (true, b'S') => UnitKind::Micros(MICROS_PER_SEC),
            _ => return Err(bad_interval(raw)),
        };
        acc.add_scaled(val, unit, raw)?;
        seen_any = true;
    }
    if !seen_any {
        return Err(bad_interval(raw));
    }
    acc.finish(overall_neg)
}

fn parse_pg_interval(s: &str, raw: &str, fields: Option<IntervalFields>) -> Result<Interval> {
    let mut tokens: Vec<&str> = s.split_whitespace().collect();
    if tokens.is_empty() {
        return Err(bad_interval(raw));
    }
    // Optional leading `@` (PostgreSQL verbose style).
    if tokens[0] == "@" {
        tokens.remove(0);
    } else if let Some(rest) = tokens[0].strip_prefix('@') {
        tokens[0] = rest;
    }
    if tokens.is_empty() {
        return Err(bad_interval(raw));
    }
    // Optional trailing `ago`.
    let mut negate_all = false;
    if tokens.last().is_some_and(|t| t.eq_ignore_ascii_case("ago")) {
        negate_all = true;
        tokens.pop();
    }
    if tokens.is_empty() {
        return Err(bad_interval(raw));
    }

    let mut acc = IvAcc::default();
    let mut i = 0;
    let mut sql_day_sign: Option<i128> = None;

    while i < tokens.len() {
        let tok = tokens[i];
        // Case 1: `HH:MM[:SS[.fff]]` (or `MM:SS` when `MINUTE TO SECOND`).
        if tok.contains(':') {
            let has_explicit_sign = tok.starts_with('+') || tok.starts_with('-');
            let is_mm_ss = fields == Some(IntervalFields::MinuteToSecond);
            let mut us = parse_hms_micros(tok, raw, is_mm_ss)?;
            if !has_explicit_sign && let Some(sign) = sql_day_sign {
                us *= sign;
            }
            acc.micros = acc.micros.checked_add(us).ok_or_else(interval_overflow)?;
            sql_day_sign = None;
            i += 1;
            continue;
        }
        // Case 2: SQL year-month literal `[-]Y-M` (not a negative number `-5`!).
        if let Some((y_part, m_part)) = split_year_month(tok) {
            let neg = y_part.starts_with('-');
            let y_abs: i64 = y_part
                .trim_start_matches(['+', '-'])
                .parse()
                .map_err(|_| bad_interval(raw))?;
            let m_abs: i64 = m_part.parse().map_err(|_| bad_interval(raw))?;
            let sign = if neg { -1i128 } else { 1i128 };
            acc.months += sign * (i128::from(y_abs) * 12 + i128::from(m_abs));
            i += 1;
            continue;
        }
        // Case 3: Number glued to unit (`5d`, `-2h`, `1.5s`) OR number followed by unit OR bare number.
        let (num_str, glued_unit) = split_num_and_unit(tok);
        if num_str.is_empty() {
            return Err(bad_interval(raw));
        }
        let val: f64 = num_str.parse().map_err(|_| bad_interval(raw))?;
        if !glued_unit.is_empty() {
            let unit = resolve_pg_unit(glued_unit).ok_or_else(|| bad_interval(raw))?;
            acc.add_scaled(val, unit, raw)?;
            sql_day_sign = None;
            i += 1;
            continue;
        }
        // Look ahead for a unit word (e.g. `1 year`, `2 days`).
        if let Some(&next) = tokens.get(i + 1)
            && let Some(unit) = resolve_pg_unit(next)
        {
            acc.add_scaled(val, unit, raw)?;
            sql_day_sign = None;
            i += 2;
            continue;
        }
        // Look ahead for SQL day-time literal `[-]D HH:MM[:SS]`.
        if let Some(&next) = tokens.get(i + 1)
            && next.contains(':')
        {
            acc.add_scaled(val, UnitKind::Days(1), raw)?;
            sql_day_sign = Some(if num_str.starts_with('-') { -1 } else { 1 });
            i += 1;
            continue;
        }
        // Bare number: use field qualifier if present, otherwise seconds (PG default).
        if i + 1 == tokens.len() {
            let unit = default_unit_for_fields(fields);
            acc.add_scaled(val, unit, raw)?;
            i += 1;
            continue;
        }
        return Err(bad_interval(raw));
    }

    acc.finish(negate_all)
}

/// Splits `[-]YYYY-MM` into `(y_part, m_part)` only when there is an interior `-` between digits.
fn split_year_month(tok: &str) -> Option<(&str, &str)> {
    let body = tok.strip_prefix(['+', '-']).unwrap_or(tok);
    let dash = body.find('-')?;
    let y = &body[..dash];
    let m = &body[dash + 1..];
    if !y.is_empty()
        && !m.is_empty()
        && y.bytes().all(|b| b.is_ascii_digit())
        && m.bytes().all(|b| b.is_ascii_digit())
    {
        let offset = tok.len() - body.len();
        Some((&tok[..offset + dash], m))
    } else {
        None
    }
}

/// Splits a token like `"-1.5hours"` into `("-1.5", "hours")`.
fn split_num_and_unit(tok: &str) -> (&str, &str) {
    let bytes = tok.as_bytes();
    let mut i = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        i += 1;
    }
    let mut seen_digit = false;
    let mut seen_dot = false;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            seen_digit = true;
            i += 1;
        } else if bytes[i] == b'.' && !seen_dot {
            seen_dot = true;
            i += 1;
        } else {
            break;
        }
    }
    if !seen_digit {
        return ("", tok);
    }
    (&tok[..i], &tok[i..])
}

/// Parses `[+|-]H:M[:S[.ffffff]]` (or `M:S[.ffffff]` if `mm_ss_if_two`) into signed `i128` µs.
fn parse_hms_micros(tok: &str, raw: &str, mm_ss_if_two: bool) -> Result<i128> {
    let (neg, body) = if let Some(r) = tok.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = tok.strip_prefix('+') {
        (false, r)
    } else {
        (false, tok)
    };
    let (hms, frac) = match body.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (body, None),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() != 2 && parts.len() != 3 {
        return Err(bad_interval(raw));
    }
    let parse_u64 = |p: &str| -> Result<u64> {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad_interval(raw));
        }
        p.parse().map_err(|_| interval_overflow())
    };
    let (h, m, s): (u64, u64, u64) = if parts.len() == 2 {
        if mm_ss_if_two {
            (0, parse_u64(parts[0])?, parse_u64(parts[1])?)
        } else {
            if frac.is_some() {
                return Err(bad_interval(raw));
            }
            (parse_u64(parts[0])?, parse_u64(parts[1])?, 0)
        }
    } else {
        (
            parse_u64(parts[0])?,
            parse_u64(parts[1])?,
            parse_u64(parts[2])?,
        )
    };
    if m > 59 || s > 59 {
        return Err(Error::DatetimeFieldOverflow {
            message: format!("interval field value out of range: {raw:?}"),
        });
    }
    let frac_us = match frac {
        None => 0i128,
        Some(f) => i128::from(parse_frac_micros(f, raw)?),
    };
    let total = i128::from(h) * i128::from(MICROS_PER_HOUR)
        + i128::from(m) * i128::from(MICROS_PER_MIN)
        + i128::from(s) * i128::from(MICROS_PER_SEC)
        + frac_us;
    Ok(if neg { -total } else { total })
}

/// Evaluates `make_date(year, month, day)` matching PostgreSQL (`year` in `1..=9999`, `month` in
/// `1..=12`, `day` in `1..=days_in_month`).
pub fn make_date(year: i32, month: i32, day: i32) -> Result<Date> {
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(Error::DatetimeFieldOverflow {
            message: format!("date field value out of range: {year}-{month:02}-{day:02}"),
        });
    }
    Date::from_ymd(
        year,
        u32::try_from(month).expect("1..=12"),
        u32::try_from(day).expect("1..=31"),
    )
}

/// Helper: invalid-value error constructor re-exported for callers needing generic invalid value.
#[allow(dead_code)]
pub(super) fn interval_invalid(msg: impl Into<String>) -> Error {
    invalid_value(msg)
}
