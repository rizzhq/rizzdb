//! Session and query [`TimeZone`] support backed by embedded IANA TZDB (`jiff-tzdb`) and a
//! self-contained `#![no_std]` RFC 8536 TZif v2/v3 + POSIX TZ parser (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::sync::Arc;

use crate::error::{Error, Result};

use super::TimestampMicros;
use super::temporal::{MICROS_PER_DAY, civil_from_days, days_from_civil, is_leap};

/// Maximum PostgreSQL fixed timezone displacement (`15:59:59`, `MAX_TZDISP_HOUR = 16`).
pub const MAX_PG_TZ_OFFSET_SECS: i32 = 15 * 3600 + 59 * 60 + 59;

/// A resolved PostgreSQL session or expression time zone (`docs/internals/sql-and-types.md`).
///
/// Cloning is $O(1)$ (`Utc` and `Fixed` copy inline or clone an `Arc<str>`, and IANA zones share a
/// pre-parsed `TzifZone` via `Arc`). Offset lookups are allocation-free $O(\log T)$ binary
/// searches over pre-parsed 64-bit transitions plus an optional POSIX TZ rule for post-transition
/// years.
#[derive(Clone, Debug, Default)]
pub enum TimeZone {
    /// Coordinated Universal Time (`UTC`, offset `0`).
    #[default]
    Utc,
    /// Fixed offset east of UTC (`offset_secs` in `-57599..=57599`), preserving PostgreSQL's
    /// `SHOW TimeZone` display spelling.
    Fixed {
        /// Seconds east of UTC (`+7200` for `+02:00`, `-18000` for `-05:00`).
        offset_secs: i32,
        /// Display name reported by `SHOW TimeZone` / `ParameterStatus("TimeZone")`.
        display: Arc<str>,
    },
    /// Parsed IANA TZif v2/v3 or POSIX DST time zone.
    Tzif(Arc<TzifZone>),
}

impl PartialEq for TimeZone {
    fn eq(&self, other: &Self) -> bool {
        self.name() == other.name()
    }
}

impl Eq for TimeZone {}

impl core::hash::Hash for TimeZone {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.name().hash(state);
    }
}

/// Pre-parsed RFC 8536 TZif v2/v3 transition table plus optional POSIX TZ footer rule.
#[derive(Debug)]
pub struct TzifZone {
    name: Arc<str>,
    transitions: Vec<i64>,
    trans_types: Vec<u8>,
    ttinfos: Vec<TtInfo>,
    pre_first: TtInfo,
    posix: Option<PosixTz>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TtInfo {
    utoff: i32,
    is_dst: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PosixTz {
    std_offset_east: i32,
    dst: Option<PosixDst>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PosixDst {
    dst_offset_east: i32,
    start: PosixRule,
    end: PosixRule,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PosixRule {
    date: PosixDate,
    /// Local wall-clock transition seconds from midnight (can be negative or > 86400 in TZif v3).
    time_secs: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PosixDate {
    /// `Mm.w.d`: month `1..=12`, week `1..=5` (`5` = last), weekday `0..=6` (`0` = Sunday).
    MonthWeekDay { month: u8, week: u8, weekday: u8 },
    /// `Jn`: 1-based day of year (`1..=365`), ignoring Feb 29.
    JulianNoLeap(u16),
    /// `n`: 0-based day of year (`0..=365`), counting Feb 29 in leap years.
    ZeroBasedJulian(u16),
}

impl TimeZone {
    /// Constant `UTC` timezone value for zero-allocation defaults (`Resources::time_zone`).
    pub const UTC: Self = Self::Utc;

    /// Canonical display name reported by `SHOW TimeZone` and `ParameterStatus("TimeZone")`.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Utc => "UTC",
            Self::Fixed { display, .. } => display,
            Self::Tzif(z) => &z.name,
        }
    }

    /// Whether this timezone is unconditionally UTC (`offset == 0`, no DST).
    #[must_use]
    pub const fn is_utc(&self) -> bool {
        matches!(self, Self::Utc)
    }

    /// Resolves a PostgreSQL string timezone specification (`SET TIME ZONE 'str'`, `AT TIME ZONE
    /// 'str'`, 3-arg `DATE_TRUNC`).
    ///
    /// Lookup order matches PostgreSQL 19:
    /// 1. `UTC` / `GMT` / `Z` / `LOCAL` / `DEFAULT` fast path.
    /// 2. Case-insensitive IANA zone lookup in `jiff-tzdb` (e.g. `Europe/Prague`, `Etc/GMT+5`).
    /// 3. Common PostgreSQL fixed-offset abbreviations (`EST`, `CET`, `PST`, `IST`, `JST`, ...).
    /// 4. POSIX timezone specification (including bare `+HH[:MM[:SS]]` / `-HH[:MM[:SS]]`,
    ///    `UTC+5`, `<+05:30>-05:30`, `EST5EDT`, `CET-1CEST,M3.5.0,M10.5.0/3`) with PostgreSQL's
    ///    POSIX sign convention (`+` = west of UTC, `-` = east of UTC).
    pub fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(bad_timezone(spec));
        }
        if trimmed.eq_ignore_ascii_case("UTC")
            || trimmed.eq_ignore_ascii_case("LOCAL")
            || trimmed.eq_ignore_ascii_case("DEFAULT")
        {
            return Ok(Self::Utc);
        }
        if trimmed.eq_ignore_ascii_case("GMT") || trimmed.eq_ignore_ascii_case("Z") {
            return Ok(Self::Fixed {
                offset_secs: 0,
                display: Arc::from(trimmed),
            });
        }
        // Check PostgreSQL fixed-offset abbreviations before IANA so `EST`/`CET`/etc. match PG
        // when also present or aliased, except full IANA names with `/`.
        if !trimmed.contains('/')
            && let Some(off) = lookup_pg_fixed_abbrev(trimmed)
        {
            return Ok(Self::Fixed {
                offset_secs: off,
                display: Arc::from(trimmed),
            });
        }
        if let Some((canonical, bytes)) = jiff_tzdb::get(trimmed) {
            if canonical == "UTC" || canonical == "Etc/UTC" {
                return Ok(Self::Fixed {
                    offset_secs: 0,
                    display: Arc::from(canonical),
                });
            }
            let zone = parse_tzif(canonical, bytes)?;
            return Ok(Self::Tzif(Arc::new(zone)));
        }
        // POSIX TZ string (including bare POSIX offset `'+05:30'`, `'UTC+5'`, `'EST5EDT'`).
        if let Some(posix) = parse_posix_tz(trimmed, true) {
            if posix.dst.is_none() {
                if posix.std_offset_east.abs() > MAX_PG_TZ_OFFSET_SECS {
                    return Err(bad_timezone(spec));
                }
                return Ok(Self::Fixed {
                    offset_secs: posix.std_offset_east,
                    display: Arc::from(trimmed),
                });
            }
            let pre_first = TtInfo {
                utoff: posix.std_offset_east,
                is_dst: false,
            };
            return Ok(Self::Tzif(Arc::new(TzifZone {
                name: Arc::from(trimmed),
                transitions: Vec::new(),
                trans_types: Vec::new(),
                ttinfos: vec![pre_first],
                pre_first,
                posix: Some(posix),
            })));
        }
        Err(bad_timezone(spec))
    }

    /// Constructs a fixed-offset [`TimeZone`] from an ISO east-of-UTC offset in seconds (used by
    /// `SET TIME ZONE -5`, `SET TIME ZONE 5.5`, `SET TIME ZONE INTERVAL '+05:30'`), matching
    /// PostgreSQL's POSIX `SHOW TimeZone` display (`<-05>+05`, `<+05:30>-05:30`).
    pub fn from_iso_offset_secs(offset_east_secs: i32) -> Result<Self> {
        if offset_east_secs.abs() > MAX_PG_TZ_OFFSET_SECS {
            return Err(Error::InvalidParameterValue {
                message: format!("time zone displacement out of range: {offset_east_secs}s"),
            });
        }
        let display = format_pg_numeric_tz_name(offset_east_secs);
        Ok(Self::Fixed {
            offset_secs: offset_east_secs,
            display: Arc::from(display),
        })
    }

    /// Returns `(offset_east_secs, is_dst)` at the given UTC epoch second (`1970-01-01 = 0`).
    #[must_use]
    pub fn offset_at_utc(&self, utc_secs: i64) -> (i32, bool) {
        match self {
            Self::Utc => (0, false),
            Self::Fixed { offset_secs, .. } => (*offset_secs, false),
            Self::Tzif(z) => z.offset_at_utc(utc_secs),
        }
    }

    /// Converts a UTC [`TimestampMicros`] instant to local wall-clock [`TimestampMicros`] in `self`.
    pub fn utc_to_local(&self, utc: TimestampMicros) -> Result<TimestampMicros> {
        let utc_secs = utc.micros().div_euclid(1_000_000);
        let (off, _) = self.offset_at_utc(utc_secs);
        let local_us = utc
            .micros()
            .checked_add(i64::from(off) * 1_000_000)
            .ok_or_else(|| Error::DatetimeFieldOverflow {
                message: "timestamp out of range".to_owned(),
            })?;
        TimestampMicros::from_micros(local_us)
    }

    /// Converts a local wall-clock [`TimestampMicros`] in `self` to a UTC [`TimestampMicros`]
    /// instant, matching PostgreSQL 19 DST semantics:
    /// - Ambiguous fall-back wall times resolve to standard time (later UTC instant).
    /// - Nonexistent spring-forward gap wall times shift forward by the DST jump.
    pub fn local_to_utc(&self, local: TimestampMicros) -> Result<TimestampMicros> {
        match self {
            Self::Utc => Ok(local),
            Self::Fixed { offset_secs, .. } => {
                let utc_us = local
                    .micros()
                    .checked_sub(i64::from(*offset_secs) * 1_000_000)
                    .ok_or_else(|| Error::DatetimeFieldOverflow {
                        message: "timestamp out of range".to_owned(),
                    })?;
                TimestampMicros::from_micros(utc_us)
            }
            Self::Tzif(z) => {
                let local_secs = local.micros().div_euclid(1_000_000);
                let rem_us = local.micros().rem_euclid(1_000_000);
                let utc_secs = z.local_secs_to_utc(local_secs);
                let utc_us = utc_secs
                    .checked_mul(1_000_000)
                    .and_then(|s| s.checked_add(rem_us))
                    .ok_or_else(|| Error::DatetimeFieldOverflow {
                        message: "timestamp out of range".to_owned(),
                    })?;
                TimestampMicros::from_micros(utc_us)
            }
        }
    }

    /// Appends PostgreSQL's ISO timezone suffix for `offset_east_secs` (`+00`, `+02`, `-05`,
    /// `+05:30`, `-05:30:15`) to `out`.
    pub fn format_offset_pg(offset_east_secs: i32, out: &mut String) {
        let sign = if offset_east_secs < 0 { '-' } else { '+' };
        let abs = offset_east_secs.unsigned_abs();
        let hh = abs / 3600;
        let mm = (abs % 3600) / 60;
        let ss = abs % 60;
        use core::fmt::Write as _;
        if ss != 0 {
            let _ = write!(out, "{sign}{hh:02}:{mm:02}:{ss:02}");
        } else if mm != 0 {
            let _ = write!(out, "{sign}{hh:02}:{mm:02}");
        } else {
            let _ = write!(out, "{sign}{hh:02}");
        }
    }
}

impl TzifZone {
    fn offset_at_utc(&self, utc_secs: i64) -> (i32, bool) {
        if self.transitions.is_empty() {
            if let Some(posix) = self.posix {
                return posix.offset_at_utc(utc_secs);
            }
            return (self.pre_first.utoff, self.pre_first.is_dst);
        }
        let idx = self.transitions.partition_point(|&t| t <= utc_secs);
        if idx == 0 {
            return (self.pre_first.utoff, self.pre_first.is_dst);
        }
        if idx == self.transitions.len()
            && let Some(posix) = self.posix
        {
            return posix.offset_at_utc(utc_secs);
        }
        let ti = usize::from(self.trans_types[idx - 1]);
        let info = self.ttinfos[ti];
        (info.utoff, info.is_dst)
    }

    fn local_secs_to_utc(&self, local_secs: i64) -> i64 {
        // Sample offsets around `local_secs` (-24h, 0, +24h) to collect all candidate offsets
        // active within one day of `local_secs` (covers every DST transition cleanly).
        let probes = [
            self.offset_at_utc(local_secs.saturating_sub(86_400)),
            self.offset_at_utc(local_secs),
            self.offset_at_utc(local_secs.saturating_add(86_400)),
        ];
        let mut valid: [(i32, bool, i64); 3] = [(0, false, 0); 3];
        let mut valid_len = 0usize;
        for (off, is_dst) in probes {
            if valid[..valid_len].iter().any(|&(o, _, _)| o == off) {
                continue;
            }
            let cand_utc = local_secs.saturating_sub(i64::from(off));
            let (check_off, check_dst) = self.offset_at_utc(cand_utc);
            if check_off == off {
                valid[valid_len] = (off, check_dst || is_dst && check_dst, cand_utc);
                valid_len += 1;
            }
        }
        if valid_len == 1 {
            return valid[0].2;
        }
        if valid_len >= 2 {
            // Fall-back fold (ambiguous wall time): PostgreSQL picks standard time (`!is_dst`),
            // or the later UTC instant if both share the same DST flag.
            let mut best = valid[0];
            for &cand in &valid[1..valid_len] {
                let better = match (cand.1, best.1) {
                    (false, true) => true,
                    (true, false) => false,
                    _ => cand.2 > best.2,
                };
                if better {
                    best = cand;
                }
            }
            return best.2;
        }
        // Spring-forward gap (nonexistent wall time): use the pre-gap offset (`probes[0].0`)
        // so `local_secs - pre_gap_off` advances forward across the gap by the DST jump,
        // matching PostgreSQL `mktime` (`2026-03-29 02:30` Europe/Prague -> `01:30Z` = `03:30+02`).
        local_secs.saturating_sub(i64::from(probes[0].0))
    }
}

impl PosixTz {
    fn offset_at_utc(&self, utc_secs: i64) -> (i32, bool) {
        let Some(dst) = self.dst else {
            return (self.std_offset_east, false);
        };
        // Determine the local year (approx using std offset, then verify transition boundaries).
        let approx_days =
            (utc_secs.saturating_add(i64::from(self.std_offset_east))).div_euclid(86_400);
        let (year, _, _) = civil_from_days(approx_days);
        // Evaluate transitions for `year` (and handle rare year-crossing times by checking year±1).
        let (start_utc, end_utc) = self.transitions_for_year(year, dst);
        if start_utc < end_utc {
            // Northern hemisphere: DST in `[start_utc, end_utc)`.
            if utc_secs >= start_utc && utc_secs < end_utc {
                (dst.dst_offset_east, true)
            } else {
                // Check if a transition from year-1 or year+1 extends across Jan 1.
                let (_, prev_end) = self.transitions_for_year(year - 1, dst);
                if utc_secs < prev_end {
                    return (dst.dst_offset_east, true);
                }
                let (next_start, _) = self.transitions_for_year(year + 1, dst);
                if utc_secs >= next_start {
                    return (dst.dst_offset_east, true);
                }
                (self.std_offset_east, false)
            }
        } else {
            // Southern hemisphere: standard time in `[end_utc, start_utc)`, DST outside.
            if utc_secs >= end_utc && utc_secs < start_utc {
                (self.std_offset_east, false)
            } else {
                let (prev_start, _) = self.transitions_for_year(year - 1, dst);
                if utc_secs < prev_start {
                    return (self.std_offset_east, false);
                }
                let (_, next_end) = self.transitions_for_year(year + 1, dst);
                if utc_secs >= next_end {
                    return (self.std_offset_east, false);
                }
                (dst.dst_offset_east, true)
            }
        }
    }

    fn transitions_for_year(&self, year: i64, dst: PosixDst) -> (i64, i64) {
        let start_day = posix_date_days(year, dst.start.date);
        let end_day = posix_date_days(year, dst.end.date);
        let start_utc =
            start_day * 86_400 + i64::from(dst.start.time_secs) - i64::from(self.std_offset_east);
        let end_utc =
            end_day * 86_400 + i64::from(dst.end.time_secs) - i64::from(dst.dst_offset_east);
        (start_utc, end_utc)
    }
}

fn posix_date_days(year: i64, date: PosixDate) -> i64 {
    match date {
        PosixDate::MonthWeekDay {
            month,
            week,
            weekday,
        } => {
            let first = days_from_civil(year, i64::from(month), 1);
            // 1970-01-01 was Thursday (4); Sunday = 0..Saturday = 6.
            let first_dow = (first + 4).rem_euclid(7);
            let delta = (i64::from(weekday) - first_dow).rem_euclid(7);
            let mut day = 1 + delta + (i64::from(week) - 1) * 7;
            let dim = i64::from(super::temporal::days_in_month(year, u32::from(month)));
            while day > dim {
                day -= 7;
            }
            first + (day - 1)
        }
        PosixDate::JulianNoLeap(n) => {
            let jan1 = days_from_civil(year, 1, 1);
            let mut offset = i64::from(n) - 1;
            if is_leap(year) && n >= 60 {
                offset += 1;
            }
            jan1 + offset
        }
        PosixDate::ZeroBasedJulian(n) => {
            let jan1 = days_from_civil(year, 1, 1);
            jan1 + i64::from(n)
        }
    }
}

fn bad_timezone(spec: &str) -> Error {
    Error::InvalidParameterValue {
        message: format!("invalid value for parameter \"TimeZone\": {spec:?}"),
    }
}

fn format_pg_numeric_tz_name(offset_east_secs: i32) -> String {
    let mut iso = String::new();
    TimeZone::format_offset_pg(offset_east_secs, &mut iso);
    let mut posix = String::new();
    TimeZone::format_offset_pg(-offset_east_secs, &mut posix);
    format!("<{iso}>{posix}")
}

/// Parses RFC 8536 TZif v1/v2/v3 binary bytes (`#![no_std]`, zero `unsafe`).
fn parse_tzif(name: &str, data: &[u8]) -> Result<TzifZone> {
    let bad = || Error::InvalidParameterValue {
        message: format!("malformed TZif data for timezone {name:?}"),
    };
    if data.len() < 44 || &data[0..4] != b"TZif" {
        return Err(bad());
    }
    let version = data[4];
    let read_u32 = |pos: usize| -> Result<usize> {
        let slice = data.get(pos..pos + 4).ok_or_else(bad)?;
        Ok(u32::from_be_bytes(slice.try_into().expect("4 bytes")) as usize)
    };
    let (v1_isut, v1_isstd, v1_leap, v1_time, v1_type, v1_char) = (
        read_u32(20)?,
        read_u32(24)?,
        read_u32(28)?,
        read_u32(32)?,
        read_u32(36)?,
        read_u32(40)?,
    );
    let (pos, is_64) = if matches!(version, b'2' | b'3' | b'4') {
        let v1_body = v1_time
            .checked_mul(5)
            .and_then(|v| v.checked_add(v1_type.checked_mul(6)?))
            .and_then(|v| v.checked_add(v1_char))
            .and_then(|v| v.checked_add(v1_leap.checked_mul(8)?))
            .and_then(|v| v.checked_add(v1_isstd))
            .and_then(|v| v.checked_add(v1_isut))
            .ok_or_else(bad)?;
        let v2_hdr = 44usize.checked_add(v1_body).ok_or_else(bad)?;
        if data.get(v2_hdr..v2_hdr + 4) != Some(b"TZif") || data.len() < v2_hdr + 44 {
            return Err(bad());
        }
        (v2_hdr, true)
    } else {
        (0, false)
    };
    let (isut, isstd, leap, timecnt, typecnt, charcnt) = (
        read_u32(pos + 20)?,
        read_u32(pos + 24)?,
        read_u32(pos + 28)?,
        read_u32(pos + 32)?,
        read_u32(pos + 36)?,
        read_u32(pos + 40)?,
    );
    if typecnt == 0 {
        return Err(bad());
    }
    let mut cur = pos + 44;
    let mut transitions = Vec::with_capacity(timecnt);
    if is_64 {
        let end = cur
            .checked_add(timecnt.checked_mul(8).ok_or_else(bad)?)
            .ok_or_else(bad)?;
        let slice = data.get(cur..end).ok_or_else(bad)?;
        for &chunk in slice.as_chunks::<8>().0 {
            transitions.push(i64::from_be_bytes(chunk));
        }
        cur = end;
    } else {
        let end = cur
            .checked_add(timecnt.checked_mul(4).ok_or_else(bad)?)
            .ok_or_else(bad)?;
        let slice = data.get(cur..end).ok_or_else(bad)?;
        for &chunk in slice.as_chunks::<4>().0 {
            transitions.push(i64::from(i32::from_be_bytes(chunk)));
        }
        cur = end;
    }
    let trans_end = cur.checked_add(timecnt).ok_or_else(bad)?;
    let trans_types = data.get(cur..trans_end).ok_or_else(bad)?.to_vec();
    for &idx in &trans_types {
        if usize::from(idx) >= typecnt {
            return Err(bad());
        }
    }
    cur = trans_end;
    let tt_end = cur
        .checked_add(typecnt.checked_mul(6).ok_or_else(bad)?)
        .ok_or_else(bad)?;
    let tt_slice = data.get(cur..tt_end).ok_or_else(bad)?;
    let mut ttinfos = Vec::with_capacity(typecnt);
    for chunk in tt_slice.as_chunks::<6>().0 {
        let utoff = i32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let is_dst = chunk[4] != 0;
        ttinfos.push(TtInfo { utoff, is_dst });
    }
    cur = tt_end;
    let leap_size = if is_64 { 12 } else { 8 };
    let tail_skip = charcnt
        .checked_add(leap.checked_mul(leap_size).ok_or_else(bad)?)
        .and_then(|v| v.checked_add(isstd))
        .and_then(|v| v.checked_add(isut))
        .ok_or_else(bad)?;
    cur = cur.checked_add(tail_skip).ok_or_else(bad)?;
    let posix = if is_64 && cur < data.len() {
        let footer = &data[cur..];
        if footer.first() == Some(&b'\n') && footer.last() == Some(&b'\n') && footer.len() >= 2 {
            if let Ok(inner) = core::str::from_utf8(&footer[1..footer.len() - 1]) {
                let trimmed = inner.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    parse_posix_tz(trimmed, false)
                }
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    let pre_first = ttinfos
        .iter()
        .copied()
        .find(|t| !t.is_dst)
        .unwrap_or(ttinfos[0]);
    Ok(TzifZone {
        name: Arc::from(name),
        transitions,
        trans_types,
        ttinfos,
        pre_first,
        posix,
    })
}

/// Parses a POSIX TZ string (`STDoffset[DST[offset][,start[/time],end[/time]]]`).
/// When `allow_bare_offset` is true, also accepts PostgreSQL bare POSIX offsets like `'+05:30'`
/// or `'-05:00'`.
fn parse_posix_tz(spec: &str, allow_bare_offset: bool) -> Option<PosixTz> {
    let bytes = spec.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut pos = 0usize;
    // Bare numeric offset (`+05:30`, `-05:00`, `+5`) in PostgreSQL `SET TIME ZONE` / `AT TIME ZONE`.
    if allow_bare_offset && matches!(bytes[0], b'+' | b'-') {
        let posix_secs = parse_posix_hms(bytes, &mut pos, false)?;
        if pos != bytes.len() {
            return None;
        }
        return Some(PosixTz {
            std_offset_east: -posix_secs,
            dst: None,
        });
    }
    // STD designator (`<...>` or ASCII letters).
    parse_posix_desig(bytes, &mut pos)?;
    let std_posix_secs = parse_posix_hms(bytes, &mut pos, false)?;
    let std_offset_east = -std_posix_secs;
    if pos == bytes.len() {
        return Some(PosixTz {
            std_offset_east,
            dst: None,
        });
    }
    // Optional DST designator + optional DST offset.
    parse_posix_desig(bytes, &mut pos)?;
    let dst_offset_east = if pos < bytes.len() && bytes[pos] != b',' {
        -parse_posix_hms(bytes, &mut pos, false)?
    } else {
        std_offset_east.checked_add(3600)?
    };
    let (start, end) = if pos == bytes.len() {
        // PostgreSQL defaults POSIX zones without explicit rules (e.g. `EST5EDT`) to US DST rules.
        (
            PosixRule {
                date: PosixDate::MonthWeekDay {
                    month: 3,
                    week: 2,
                    weekday: 0,
                },
                time_secs: 7200,
            },
            PosixRule {
                date: PosixDate::MonthWeekDay {
                    month: 11,
                    week: 1,
                    weekday: 0,
                },
                time_secs: 7200,
            },
        )
    } else {
        if bytes[pos] != b',' {
            return None;
        }
        pos += 1;
        let start = parse_posix_rule(bytes, &mut pos)?;
        if bytes.get(pos) != Some(&b',') {
            return None;
        }
        pos += 1;
        let end = parse_posix_rule(bytes, &mut pos)?;
        if pos != bytes.len() {
            return None;
        }
        (start, end)
    };
    Some(PosixTz {
        std_offset_east,
        dst: Some(PosixDst {
            dst_offset_east,
            start,
            end,
        }),
    })
}

fn parse_posix_desig(bytes: &[u8], pos: &mut usize) -> Option<()> {
    if bytes.get(*pos) == Some(&b'<') {
        *pos += 1;
        let start = *pos;
        while *pos < bytes.len() && bytes[*pos] != b'>' {
            *pos += 1;
        }
        if *pos == start || bytes.get(*pos) != Some(&b'>') {
            return None;
        }
        *pos += 1;
        Some(())
    } else {
        let start = *pos;
        while *pos < bytes.len() && bytes[*pos].is_ascii_alphabetic() {
            *pos += 1;
        }
        if *pos - start < 2 {
            return None;
        }
        Some(())
    }
}

fn parse_posix_hms(bytes: &[u8], pos: &mut usize, extended_hours: bool) -> Option<i32> {
    let neg = match bytes.get(*pos) {
        Some(b'-') => {
            *pos += 1;
            true
        }
        Some(b'+') => {
            *pos += 1;
            false
        }
        _ => false,
    };
    let h = parse_uint(bytes, pos, if extended_hours { 3 } else { 2 })?;
    let max_h = if extended_hours { 167 } else { 24 };
    if h > max_h {
        return None;
    }
    let m = if bytes.get(*pos) == Some(&b':') {
        *pos += 1;
        let v = parse_uint(bytes, pos, 2)?;
        if v >= 60 {
            return None;
        }
        v
    } else {
        0
    };
    let s = if bytes.get(*pos) == Some(&b':') {
        *pos += 1;
        let v = parse_uint(bytes, pos, 2)?;
        if v >= 60 {
            return None;
        }
        v
    } else {
        0
    };
    let mag = (h as i32) * 3600 + (m as i32) * 60 + (s as i32);
    Some(if neg { -mag } else { mag })
}

fn parse_posix_rule(bytes: &[u8], pos: &mut usize) -> Option<PosixRule> {
    let date = match bytes.get(*pos) {
        Some(b'M' | b'm') => {
            *pos += 1;
            let month = parse_uint(bytes, pos, 2)?;
            if !(1..=12).contains(&month) || bytes.get(*pos) != Some(&b'.') {
                return None;
            }
            *pos += 1;
            let week = parse_uint(bytes, pos, 1)?;
            if !(1..=5).contains(&week) || bytes.get(*pos) != Some(&b'.') {
                return None;
            }
            *pos += 1;
            let weekday = parse_uint(bytes, pos, 1)?;
            if weekday > 6 {
                return None;
            }
            PosixDate::MonthWeekDay {
                month: month as u8,
                week: week as u8,
                weekday: weekday as u8,
            }
        }
        Some(b'J' | b'j') => {
            *pos += 1;
            let n = parse_uint(bytes, pos, 3)?;
            if !(1..=365).contains(&n) {
                return None;
            }
            PosixDate::JulianNoLeap(n as u16)
        }
        Some(b'0'..=b'9') => {
            let n = parse_uint(bytes, pos, 3)?;
            if n > 365 {
                return None;
            }
            PosixDate::ZeroBasedJulian(n as u16)
        }
        _ => return None,
    };
    let time_secs = if bytes.get(*pos) == Some(&b'/') {
        *pos += 1;
        parse_posix_hms(bytes, pos, true)?
    } else {
        7200
    };
    Some(PosixRule { date, time_secs })
}

fn parse_uint(bytes: &[u8], pos: &mut usize, max_digits: usize) -> Option<u32> {
    let start = *pos;
    let mut val = 0u32;
    while *pos < bytes.len() && (*pos - start) < max_digits && bytes[*pos].is_ascii_digit() {
        val = val * 10 + u32::from(bytes[*pos] - b'0');
        *pos += 1;
    }
    if *pos == start { None } else { Some(val) }
}

/// Common PostgreSQL fixed-offset timezone abbreviations.
pub(crate) fn lookup_pg_fixed_abbrev(abbrev: &str) -> Option<i32> {
    let h = |hours: i32| hours * 3600;
    let hm = |hours: i32, mins: i32| {
        if hours < 0 {
            hours * 3600 - mins * 60
        } else {
            hours * 3600 + mins * 60
        }
    };
    Some(match abbrev.to_ascii_uppercase().as_str() {
        "UTC" | "GMT" | "Z" | "UCT" | "WET" => 0,
        "WEST" | "BST" | "CET" | "WAT" => h(1),
        "CEST" | "EET" | "CAT" | "SAST" => h(2),
        "EEST" | "MSK" | "EAT" | "TRT" | "AST_ARABIA" => h(3),
        "IRST" => hm(3, 30),
        "GST" | "AZT" | "GET" => h(4),
        "AFT" => hm(4, 30),
        "PKT" | "UZT" | "YEKT" => h(5),
        "IST" => hm(5, 30),
        "NPT" => hm(5, 45),
        "ALMT" | "BTT" => h(6),
        "MMT" => hm(6, 30),
        "ICT" | "WIB" | "KRAT" => h(7),
        "SGT" | "HKT" | "CST_CHINA" | "AWST" | "MYT" | "PHT" | "WITA" => h(8),
        "JST" | "KST" | "WIT" => h(9),
        "ACST" => hm(9, 30),
        "AEST" | "VLAT" => h(10),
        "ACDT" => hm(10, 30),
        "AEDT" | "SBT" => h(11),
        "NZST" | "FJT" => h(12),
        "NZDT" | "TOT" => h(13),
        "CVT" | "AZOT" => h(-1),
        "FNT" | "GST_SG" => h(-2),
        "BRT" | "ART" | "CLT" | "ADT" => h(-3),
        "NST" => hm(-3, 30),
        "NDT" => hm(-2, 30),
        "AST" | "EDT" | "VET" | "BOT" | "PYT" => h(-4),
        "EST" | "CDT" | "COT" | "PET" | "ECT" => h(-5),
        "CST" | "MDT" => h(-6),
        "MST" | "PDT" => h(-7),
        "PST" | "AKDT" => h(-8),
        "AKST" => h(-9),
        "HST" => h(-10),
        "SST" | "NUT" => h(-11),
        _ => return None,
    })
}

/// Helper: adds a `micros` delta to a UTC instant with calendar month/day shifting in `tz`
/// following PostgreSQL `timestamptz` interval arithmetic.
pub(crate) fn add_interval_to_timestamptz(
    ts: TimestampMicros,
    iv: super::Interval,
    tz: &TimeZone,
) -> Result<TimestampMicros> {
    if tz.is_utc() || (iv.months() == 0 && iv.days() == 0) {
        return iv.add_to_timestamp(ts);
    }
    // 1. Convert UTC instant to local wall clock in `tz`.
    let local = tz.utc_to_local(ts)?;
    // 2. Shift calendar months and days in local wall clock.
    let cal_only = super::Interval::new(iv.months(), iv.days(), 0);
    let shifted_local = cal_only.add_to_timestamp(local)?;
    // 3. Convert shifted wall clock back to UTC instant in `tz`.
    let shifted_utc = tz.local_to_utc(shifted_local)?;
    // 4. Add elapsed time component (`iv.micros()`) in real UTC microseconds.
    let final_us = shifted_utc
        .micros()
        .checked_add(iv.micros())
        .ok_or_else(|| Error::DatetimeFieldOverflow {
            message: "timestamp out of range".to_owned(),
        })?;
    TimestampMicros::from_micros(final_us)
}

/// Helper: converts UTC `ts` to local civil `(year, month, day, time_of_day_us, offset_east_secs)`
/// in `tz`.
pub(crate) fn decompose_timestamptz_in_tz(
    ts: TimestampMicros,
    tz: &TimeZone,
) -> (i64, u32, u32, i64, i32) {
    let utc_secs = ts.micros().div_euclid(1_000_000);
    let (off, _) = tz.offset_at_utc(utc_secs);
    let local_us = i128::from(ts.micros()) + i128::from(off) * 1_000_000;
    let day_us = i128::from(MICROS_PER_DAY);
    let days = local_us.div_euclid(day_us) as i64;
    let tod = local_us.rem_euclid(day_us) as i64;
    let (y, m, d) = civil_from_days(days);
    (y, m, d, tod, off)
}
