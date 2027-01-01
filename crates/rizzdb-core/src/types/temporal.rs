//! [`Date`], [`TimestampMicros`], UUID, and PostgreSQL float text/binary helpers (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use core::fmt;

use crate::error::{Error, Result};

use super::value_wire::hex_nibble;
#[cfg(doc)]
use super::{DataType, PhysicalType};
use super::{Date, POW10, TimestampMicros, invalid_value};

/// Days from 1970-01-01 to `y-m-d` (Howard Hinnant's `days_from_civil`; any month and day in
/// range).
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of `z` days from 1970-01-01 (Hinnant's `civil_from_days`).
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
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

pub(crate) fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub(crate) fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        2 if is_leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

pub(super) const MICROS_PER_DAY: i64 = 86_400_000_000;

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

    #[inline]
    pub(crate) const fn from_days_raw(days: i32) -> Date {
        Date(days)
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

    #[inline]
    pub(crate) const fn from_micros_raw(micros: i64) -> TimestampMicros {
        TimestampMicros(micros)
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
                kind: crate::QueryErrorKind::Syntax,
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
            "isoyear" | "isoyears" => thu_year as f64,
            "decade" | "decades" => f64::from(year / 10),
            "century" | "centuries" => f64::from((year - 1) / 100 + 1),
            "millennium" | "millennia" | "millenniums" => f64::from((year - 1) / 1000 + 1),
            "hour" | "hours" => hour as f64,
            "minute" | "minutes" => minute as f64,
            "second" | "seconds" => (second as f64) + (micro as f64) / 1_000_000.0,
            "millisecond" | "milliseconds" => (second as f64) * 1_000.0 + (micro as f64) / 1_000.0,
            "microsecond" | "microseconds" => (second as f64) * 1_000_000.0 + (micro as f64),
            "epoch" => (self.0 as f64) / 1_000_000.0,
            _ => {
                return Err(Error::InvalidQuery {
                    kind: crate::QueryErrorKind::Syntax,
                    message: format!("unsupported EXTRACT/DATE_PART field {field:?}"),
                });
            }
        })
    }

    /// Truncates this UTC `TIMESTAMPTZ` instant to `field` in `tz`, matching PostgreSQL
    /// `timestamptz_trunc_internal` (`docs/internals/sql-and-types.md`): sub-day units preserve the instant's offset
    /// across fall-back folds, while `day` and coarser units re-resolve the offset at local
    /// midnight.
    pub fn date_trunc_in_tz(self, field: &str, tz: &super::TimeZone) -> Result<TimestampMicros> {
        if tz.is_utc() {
            return self.date_trunc(field);
        }
        let lower = field.to_ascii_lowercase();
        let utc_secs = self.0.div_euclid(1_000_000);
        let (off, _) = tz.offset_at_utc(utc_secs);
        let off_us = i64::from(off) * 1_000_000;
        let local_us = self
            .0
            .checked_add(off_us)
            .ok_or_else(|| Error::DatetimeFieldOverflow {
                message: "timestamp out of range".to_owned(),
            })?;
        let local = TimestampMicros::from_micros(local_us)?;
        let trunc_local = local.date_trunc(&lower)?;
        let redo_tz = !matches!(
            lower.as_str(),
            "microsecond"
                | "microseconds"
                | "millisecond"
                | "milliseconds"
                | "second"
                | "seconds"
                | "minute"
                | "minutes"
                | "hour"
                | "hours"
        );
        if redo_tz {
            tz.local_to_utc(trunc_local)
        } else {
            let utc = trunc_local.micros().checked_sub(off_us).ok_or_else(|| {
                Error::DatetimeFieldOverflow {
                    message: "timestamp out of range".to_owned(),
                }
            })?;
            TimestampMicros::from_micros(utc)
        }
    }

    /// Extracts a SQL `EXTRACT` / `DATE_PART` field from this UTC `TIMESTAMPTZ` in `tz`
    /// (`docs/internals/sql-and-types.md`): `epoch` is always UTC seconds, `timezone`/`timezone_hour`/`timezone_minute`
    /// report the active east-of-UTC displacement, and civil fields use the local wall clock.
    #[allow(clippy::cast_precision_loss)]
    pub fn extract_field_in_tz(self, field: &str, tz: &super::TimeZone) -> Result<f64> {
        let lower = field.to_ascii_lowercase();
        match lower.as_str() {
            "epoch" => return Ok((self.0 as f64) / 1_000_000.0),
            "timezone" => {
                let (off, _) = tz.offset_at_utc(self.0.div_euclid(1_000_000));
                return Ok(f64::from(off));
            }
            "timezone_hour" => {
                let (off, _) = tz.offset_at_utc(self.0.div_euclid(1_000_000));
                return Ok(f64::from(off / 3600));
            }
            "timezone_minute" => {
                let (off, _) = tz.offset_at_utc(self.0.div_euclid(1_000_000));
                return Ok(f64::from((off % 3600) / 60));
            }
            _ => {}
        }
        if tz.is_utc() {
            return self.extract_field(&lower);
        }
        let local = tz.utc_to_local(self)?;
        local.extract_field(&lower)
    }
}

impl TimestampMicros {
    fn parse_pg_local(trimmed: &str) -> Result<TimestampMicros> {
        if !trimmed.contains(['T', 't', ' '])
            && let Ok(d) = Date::parse(trimmed)
        {
            return TimestampMicros::from_micros(i64::from(d.days()) * MICROS_PER_DAY);
        }
        Self::parse(trimmed)
    }

    /// Parses a PostgreSQL timestamp string, accepting date-only `YYYY-MM-DD` strings (promoted
    /// to `00:00:00`) and ignoring a single valid trailing timezone offset/abbreviation (matching
    /// PostgreSQL `timestamp_in`).
    pub fn parse_pg(text: &str) -> Result<TimestampMicros> {
        let (ts_part, _) = split_tz_suffix(text.trim())?;
        Self::parse_pg_local(ts_part.trim_end())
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

    /// Parses a PostgreSQL `TIMESTAMPTZ` string with optional explicit offset/abbreviation,
    /// falling back to `tz` when the literal omits an explicit timezone suffix (`docs/internals/sql-and-types.md`).
    pub fn parse_pg_tz_in(text: &str, tz: &super::TimeZone) -> Result<TimestampMicros> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidDatetimeFormat {
                message: "invalid input syntax for type timestamp with time zone: \"\"".to_owned(),
            });
        }
        let (ts_part, explicit_offset) = split_tz_suffix(trimmed)?;
        let base = Self::parse_pg_local(ts_part.trim_end())?;
        let Some(offset_secs) = explicit_offset else {
            return tz.local_to_utc(base);
        };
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

    /// Parses a PostgreSQL `TIMESTAMPTZ` string assuming UTC when no explicit offset is present.
    pub fn parse_pg_tz(text: &str) -> Result<TimestampMicros> {
        Self::parse_pg_tz_in(text, &super::TimeZone::UTC)
    }

    /// Parses a PostgreSQL `TIMESTAMPTZ` string only if it carries an explicit timezone offset
    /// (making the resulting UTC instant independent of session `TimeZone`). Returns `None` if no
    /// explicit offset is present.
    pub fn parse_pg_tz_explicit_offset(text: &str) -> Option<Result<TimestampMicros>> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (ts_part, explicit_offset) = match split_tz_suffix(trimmed) {
            Ok(pair) => pair,
            Err(e) => return Some(Err(e)),
        };
        let offset_secs = explicit_offset?;
        let base = match Self::parse_pg_local(ts_part.trim_end()) {
            Ok(b) => b,
            Err(e) => return Some(Err(e)),
        };
        let Some(offset_us) = offset_secs.checked_mul(1_000_000) else {
            return Some(Err(Error::DatetimeFieldOverflow {
                message: "timestamp with time zone offset overflow".to_owned(),
            }));
        };
        let Some(utc) = base.micros().checked_sub(offset_us) else {
            return Some(Err(Error::DatetimeFieldOverflow {
                message: "timestamp with time zone out of range".to_owned(),
            }));
        };
        Some(Self::from_micros(utc))
    }

    /// Formats this UTC timestamp in PostgreSQL `ISO, MDY` `TIMESTAMPTZ` text format in `tz`
    /// (`YYYY-MM-DD HH:MM:SS[.frac]±HH[:MM[:SS]]` with trailing fractional zeros trimmed;
    /// `docs/internals/sql-and-types.md`).
    pub fn format_pg_tz_in(&self, tz: &super::TimeZone) -> String {
        if tz.is_utc() {
            return self.format_pg_tz();
        }
        let (y, m, d, of_day, off) = super::timezone::decompose_timestamptz_in_tz(*self, tz);
        let (secs, us) = (of_day / 1_000_000, of_day % 1_000_000);
        let mut out = if us != 0 {
            let frac = format!("{us:06}");
            let trimmed = frac.trim_end_matches('0');
            format!(
                "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{trimmed}",
                secs / 3600,
                secs / 60 % 60,
                secs % 60
            )
        } else {
            format!(
                "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
                secs / 3600,
                secs / 60 % 60,
                secs % 60
            )
        };
        super::TimeZone::format_offset_pg(off, &mut out);
        out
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

fn split_tz_suffix(s: &str) -> Result<(&str, Option<i64>)> {
    // Strip trailing `Z`/`z`.
    if let Some(prefix) = s.strip_suffix(['Z', 'z'])
        && !prefix.is_empty()
    {
        return Ok((prefix, Some(0)));
    }
    // Strip trailing whitespace + PostgreSQL fixed-offset abbreviation (`UTC`, `GMT`, `EST`,
    // `CET`, `CEST`, `PST`, `IST`, ...).
    if let Some(ws_idx) = s.rfind(|c: char| c.is_ascii_whitespace()) {
        let tail = &s[ws_idx + 1..];
        if !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_')
            && let Some(off) = super::timezone::lookup_pg_fixed_abbrev(tail)
        {
            return Ok((&s[..ws_idx], Some(i64::from(off))));
        }
    }
    // Look for `+` or `-` ONLY after the date/time separator (`T`, `t`, or space preceded by a digit).
    let bytes = s.as_bytes();
    let Some(sep_idx) = (1..bytes.len())
        .find(|&i| matches!(bytes[i], b'T' | b't' | b' ') && bytes[i - 1].is_ascii_digit())
    else {
        return Ok((s, None));
    };
    let time_and_tz = &s[sep_idx + 1..];
    let Some(sign_rel) = time_and_tz.rfind(['+', '-']) else {
        return Ok((s, None));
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
    Ok((prefix, Some(sign * (h * 3600 + m * 60 + sec))))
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
/// maps, and memcomparable key encodings (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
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
