//! PostgreSQL `to_char` (temporal & interval), `to_date`, and `to_timestamp` built-ins.

#![deny(clippy::indexing_slicing)]

use std::fmt::Write as _;

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::types::{Date, Interval, TimeZone, TimestampMicros};
use rizzdb_core::{Error, Result, Value};

use super::num_fmt::eval_to_char_number;
use super::{MAX_SCALAR_STRING_BYTES, invalid, reserve_scalar_bytes, value_data_type};

#[inline]
fn matches_ascii_ci(bytes: &[u8], i: usize, pat: &[u8]) -> bool {
    bytes
        .get(i..i.saturating_add(pat.len()))
        .is_some_and(|slice| slice.eq_ignore_ascii_case(pat))
}

#[inline]
fn matches_ascii_exact(bytes: &[u8], i: usize, pat: &[u8]) -> bool {
    bytes.get(i..i.saturating_add(pat.len())) == Some(pat)
}

const MONTHS_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const DAYS_FULL: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const DAYS_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const ROMAN_MONTHS: [&str; 12] = [
    "I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII",
];

fn dt_err(message: impl Into<String>) -> Error {
    Error::InvalidValue {
        message: message.into(),
    }
}

pub(super) fn try_eval(name: &str, args: &[Value], rc: &dyn Resources) -> Option<Result<Value>> {
    match name {
        "TO_CHAR" => Some(eval_to_char(args, rc)),
        "TO_DATE" => Some(eval_to_date(args, rc)),
        "TO_TIMESTAMP" => Some(eval_to_timestamp(args, rc)),
        _ => None,
    }
}

fn eval_to_char(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    let [arg0, arg1] = args else {
        return Err(invalid("TO_CHAR requires exactly 2 arguments"));
    };
    if matches!(arg0, Value::Null) || matches!(arg1, Value::Null) {
        return Ok(Value::Null);
    }
    let Value::Text(fmt) = arg1 else {
        return Err(invalid(format!(
            "TO_CHAR format must be text, found {:?}",
            value_data_type(arg1)
        )));
    };
    if let Some(d) = arg0.as_date() {
        let fields = TemporalParts::from_date(d);
        let out = format_dch(&fields, fmt, rc)?;
        return Ok(Value::text(&out));
    }
    if let Some((ts, with_tz)) = arg0.as_timestamp_micros() {
        let fields = if with_tz {
            TemporalParts::from_timestamptz(ts, rc.time_zone())?
        } else {
            TemporalParts::from_timestamp(ts)
        };
        let out = format_dch(&fields, fmt, rc)?;
        return Ok(Value::text(&out));
    }
    if let Some(iv) = arg0.as_interval() {
        let out = format_interval_dch(iv, fmt, rc)?;
        return Ok(Value::text(&out));
    }
    if arg0.numeric_to_f64().is_some() {
        let out = eval_to_char_number(arg0, fmt, rc)?;
        return Ok(Value::text(&out));
    }
    Err(invalid(format!(
        "TO_CHAR does not support argument type {:?}",
        value_data_type(arg0)
    )))
}

struct TemporalParts {
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
    micros: u32,
    days_since_epoch: i32,
    tz_offset_secs: Option<i32>,
    tz_abbr: String,
}

impl TemporalParts {
    fn from_date(d: Date) -> Self {
        let (year, month, day) = d.ymd();
        Self {
            year,
            month,
            day,
            hour: 0,
            min: 0,
            sec: 0,
            micros: 0,
            days_since_epoch: d.days(),
            tz_offset_secs: None,
            tz_abbr: String::new(),
        }
    }

    fn from_timestamp(ts: TimestampMicros) -> Self {
        let total = ts.micros();
        let days = total.div_euclid(86_400_000_000) as i32;
        let rem = total.rem_euclid(86_400_000_000);
        let d = Date::from_days(days).unwrap_or(Date::MIN);
        let (year, month, day) = d.ymd();
        let secs = rem / 1_000_000;
        let micros = (rem % 1_000_000) as u32;
        Self {
            year,
            month,
            day,
            hour: (secs / 3600) as u32,
            min: ((secs % 3600) / 60) as u32,
            sec: (secs % 60) as u32,
            micros,
            days_since_epoch: days,
            tz_offset_secs: None,
            tz_abbr: String::new(),
        }
    }

    fn from_timestamptz(ts: TimestampMicros, tz: &TimeZone) -> Result<Self> {
        let local = tz.utc_to_local(ts)?;
        let (off, _) = tz.offset_at_utc(ts.micros().div_euclid(1_000_000));
        let mut p = Self::from_timestamp(local);
        p.tz_offset_secs = Some(off);
        p.tz_abbr = tz.name().to_owned();
        Ok(p)
    }

    /// 0 = Sunday .. 6 = Saturday.
    fn dow_sun0(&self) -> usize {
        (self.days_since_epoch + 4).rem_euclid(7) as usize
    }

    /// 1 = Monday .. 7 = Sunday.
    fn iso_dow(&self) -> u32 {
        let d = self.dow_sun0();
        if d == 0 { 7 } else { d as u32 }
    }

    fn doy(&self) -> u32 {
        let jan1 = Date::from_ymd(self.year, 1, 1).unwrap_or(Date::MIN);
        (self.days_since_epoch - jan1.days() + 1) as u32
    }

    fn iso_year_week(&self) -> (i32, u32, u32) {
        let dow = self.iso_dow() as i32;
        let thu_days = self.days_since_epoch + (4 - dow);
        let thu = Date::from_days(thu_days).unwrap_or(Date::MIN);
        let (iso_y, _, _) = thu.ymd();
        let jan4 = Date::from_ymd(iso_y, 1, 4).unwrap_or(Date::MIN);
        let jan4_dow = {
            let d = (jan4.days() + 4).rem_euclid(7);
            if d == 0 { 7 } else { d }
        };
        let week1_mon = jan4.days() - (jan4_dow - 1);
        let iddd = (self.days_since_epoch - week1_mon + 1) as u32;
        let iw = (iddd - 1) / 7 + 1;
        (iso_y, iw, iddd)
    }
}

fn ordinal_suffix(n: i64, upper: bool) -> &'static str {
    let abs = n.unsigned_abs() % 100;
    let s = if (11..=13).contains(&abs) {
        "th"
    } else {
        match abs % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    };
    if upper {
        match s {
            "st" => "ST",
            "nd" => "ND",
            "rd" => "RD",
            _ => "TH",
        }
    } else {
        s
    }
}

#[derive(Clone, Copy)]
enum DchTok {
    Yyyy,
    Yyy,
    Yy,
    Y,
    YCommaYyy,
    Iyyy,
    Iyy,
    Iy,
    I,
    Iw,
    Iddd,
    Id,
    Mm,
    MonthUpper,
    MonthCap,
    MonthLower,
    MonUpper,
    MonCap,
    MonLower,
    RmUpper,
    RmLower,
    Ddd,
    Dd,
    D,
    DayUpper,
    DayCap,
    DayLower,
    DyUpper,
    DyCap,
    DyLower,
    Hh24,
    Hh12,
    Mi,
    Ss,
    Ssss,
    Ms,
    Us,
    Ff(u8),
    AmUpper,
    AmLower,
    AmDotsUpper,
    AmDotsLower,
    Q,
    Cc,
    J,
    Ww,
    W,
    Of,
    Tzh,
    Tzm,
    TzUpper,
    TzLower,
}

fn match_dch_token(s: &str) -> Option<(DchTok, usize)> {
    const TABLE: &[(&str, DchTok)] = &[
        ("Y,YYY", DchTok::YCommaYyy),
        ("y,yyy", DchTok::YCommaYyy),
        ("MONTH", DchTok::MonthUpper),
        ("Month", DchTok::MonthCap),
        ("month", DchTok::MonthLower),
        ("SSSSS", DchTok::Ssss),
        ("sssss", DchTok::Ssss),
        ("YYYY", DchTok::Yyyy),
        ("yyyy", DchTok::Yyyy),
        ("IYYY", DchTok::Iyyy),
        ("iyyy", DchTok::Iyyy),
        ("IDDD", DchTok::Iddd),
        ("iddd", DchTok::Iddd),
        ("HH24", DchTok::Hh24),
        ("hh24", DchTok::Hh24),
        ("HH12", DchTok::Hh12),
        ("hh12", DchTok::Hh12),
        ("SSSS", DchTok::Ssss),
        ("ssss", DchTok::Ssss),
        ("A.M.", DchTok::AmDotsUpper),
        ("P.M.", DchTok::AmDotsUpper),
        ("a.m.", DchTok::AmDotsLower),
        ("p.m.", DchTok::AmDotsLower),
        ("YYY", DchTok::Yyy),
        ("yyy", DchTok::Yyy),
        ("IYY", DchTok::Iyy),
        ("iyy", DchTok::Iyy),
        ("MON", DchTok::MonUpper),
        ("Mon", DchTok::MonCap),
        ("mon", DchTok::MonLower),
        ("DDD", DchTok::Ddd),
        ("ddd", DchTok::Ddd),
        ("DAY", DchTok::DayUpper),
        ("Day", DchTok::DayCap),
        ("day", DchTok::DayLower),
        ("TZH", DchTok::Tzh),
        ("tzh", DchTok::Tzh),
        ("TZM", DchTok::Tzm),
        ("tzm", DchTok::Tzm),
        ("FF1", DchTok::Ff(1)),
        ("ff1", DchTok::Ff(1)),
        ("FF2", DchTok::Ff(2)),
        ("ff2", DchTok::Ff(2)),
        ("FF3", DchTok::Ff(3)),
        ("ff3", DchTok::Ff(3)),
        ("FF4", DchTok::Ff(4)),
        ("ff4", DchTok::Ff(4)),
        ("FF5", DchTok::Ff(5)),
        ("ff5", DchTok::Ff(5)),
        ("FF6", DchTok::Ff(6)),
        ("ff6", DchTok::Ff(6)),
        ("YY", DchTok::Yy),
        ("yy", DchTok::Yy),
        ("IY", DchTok::Iy),
        ("iy", DchTok::Iy),
        ("IW", DchTok::Iw),
        ("iw", DchTok::Iw),
        ("ID", DchTok::Id),
        ("id", DchTok::Id),
        ("MM", DchTok::Mm),
        ("mm", DchTok::Mm),
        ("RM", DchTok::RmUpper),
        ("rm", DchTok::RmLower),
        ("DD", DchTok::Dd),
        ("dd", DchTok::Dd),
        ("DY", DchTok::DyUpper),
        ("Dy", DchTok::DyCap),
        ("dy", DchTok::DyLower),
        ("HH", DchTok::Hh12),
        ("hh", DchTok::Hh12),
        ("MI", DchTok::Mi),
        ("mi", DchTok::Mi),
        ("SS", DchTok::Ss),
        ("ss", DchTok::Ss),
        ("MS", DchTok::Ms),
        ("ms", DchTok::Ms),
        ("US", DchTok::Us),
        ("us", DchTok::Us),
        ("AM", DchTok::AmUpper),
        ("PM", DchTok::AmUpper),
        ("am", DchTok::AmLower),
        ("pm", DchTok::AmLower),
        ("CC", DchTok::Cc),
        ("cc", DchTok::Cc),
        ("WW", DchTok::Ww),
        ("ww", DchTok::Ww),
        ("OF", DchTok::Of),
        ("of", DchTok::Of),
        ("TZ", DchTok::TzUpper),
        ("tz", DchTok::TzLower),
        ("Y", DchTok::Y),
        ("y", DchTok::Y),
        ("I", DchTok::I),
        ("i", DchTok::I),
        ("D", DchTok::D),
        ("d", DchTok::D),
        ("Q", DchTok::Q),
        ("q", DchTok::Q),
        ("J", DchTok::J),
        ("j", DchTok::J),
        ("W", DchTok::W),
        ("w", DchTok::W),
    ];
    for &(pat, tok) in TABLE {
        if s.starts_with(pat) {
            return Some((tok, pat.len()));
        }
    }
    None
}

fn push_num(out: &mut String, val: i64, width: usize, fm: bool) {
    if fm {
        let _ = write!(out, "{val}");
    } else {
        let _ = write!(out, "{val:0width$}");
    }
}

fn push_padded_word(out: &mut String, word: &str, fm: bool) {
    out.push_str(word);
    if !fm {
        for _ in word.len()..9 {
            out.push(' ');
        }
    }
}

fn ensure_dch_room(out_len: usize, add_bytes: usize, guard: &mut Reservation<'_>) -> Result<()> {
    let next = out_len.saturating_add(add_bytes);
    if next > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: next,
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    if next > guard.bytes() {
        guard.grow(next - guard.bytes())?;
    }
    Ok(())
}

fn format_dch(p: &TemporalParts, fmt: &str, rc: &dyn Resources) -> Result<String> {
    let mut guard =
        reserve_scalar_bytes(rc, fmt.len().saturating_mul(4).min(MAX_SCALAR_STRING_BYTES))?;
    let mut out = String::new();
    let bytes = fmt.as_bytes();
    let mut i = 0usize;
    let mut steps = 0u64;
    while let Some(&b) = bytes.get(i) {
        if (steps & 0xff) == 0 {
            rc.check_cancel()?;
        }
        steps = steps.wrapping_add(1);
        if b == b'"' {
            i += 1;
            while let Some(&qb) = bytes.get(i) {
                if (steps & 0xff) == 0 {
                    rc.check_cancel()?;
                }
                steps = steps.wrapping_add(1);
                if qb == b'\\' && i + 1 < bytes.len() {
                    i += 1;
                    let Some(ch) = fmt.get(i..).and_then(|s| s.chars().next()) else {
                        break;
                    };
                    ensure_dch_room(out.len(), ch.len_utf8(), &mut guard)?;
                    out.push(ch);
                    i += ch.len_utf8();
                } else if qb == b'"' {
                    i += 1;
                    break;
                } else {
                    let Some(ch) = fmt.get(i..).and_then(|s| s.chars().next()) else {
                        break;
                    };
                    ensure_dch_room(out.len(), ch.len_utf8(), &mut guard)?;
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 1;
            let Some(ch) = fmt.get(i..).and_then(|s| s.chars().next()) else {
                break;
            };
            ensure_dch_room(out.len(), ch.len_utf8(), &mut guard)?;
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        let mut fm = false;
        let save_mod = i;
        while matches_ascii_ci(bytes, i, b"FM") || matches_ascii_ci(bytes, i, b"TM") {
            if (steps & 0xff) == 0 {
                rc.check_cancel()?;
            }
            steps = steps.wrapping_add(1);
            fm = true;
            i += 2;
        }
        let Some((tok, len)) = fmt.get(i..).and_then(match_dch_token) else {
            // Modifiers without a following token are emitted literally.
            if i > save_mod {
                if let Some(lit) = fmt.get(save_mod..i) {
                    ensure_dch_room(out.len(), lit.len(), &mut guard)?;
                    out.push_str(lit);
                }
                continue;
            }
            let Some(ch) = fmt.get(i..).and_then(|s| s.chars().next()) else {
                break;
            };
            ensure_dch_room(out.len(), ch.len_utf8(), &mut guard)?;
            out.push(ch);
            i += ch.len_utf8();
            continue;
        };
        i += len;

        // Optional ordinal suffix `TH` / `th`
        let ord_suffix: Option<bool> = if matches_ascii_exact(bytes, i, b"TH") {
            i += 2;
            Some(true)
        } else if matches_ascii_exact(bytes, i, b"th") {
            i += 2;
            Some(false)
        } else {
            None
        };

        let max_tok_bytes = match tok {
            DchTok::MonthUpper | DchTok::MonthCap | DchTok::MonthLower => 9,
            DchTok::DayUpper | DchTok::DayCap | DchTok::DayLower => 9,
            DchTok::TzUpper | DchTok::TzLower => p.tz_abbr.len().saturating_mul(3),
            DchTok::Of => 10,
            DchTok::J => 12,
            DchTok::Ssss => 12,
            DchTok::YCommaYyy => 16,
            _ => 12,
        }
        .saturating_add(if ord_suffix.is_some() { 2 } else { 0 });
        ensure_dch_room(out.len(), max_tok_bytes, &mut guard)?;

        let month_idx = p.month.saturating_sub(1) as usize;
        let dow_idx = p.dow_sun0();
        let mut numeric_for_ord: Option<i64> = None;
        match tok {
            DchTok::Yyyy => {
                push_num(&mut out, i64::from(p.year), 4, fm);
                numeric_for_ord = Some(i64::from(p.year));
            }
            DchTok::YCommaYyy => {
                let _ = write!(out, "{},{:03}", p.year / 1000, p.year.abs() % 1000);
                numeric_for_ord = Some(i64::from(p.year));
            }
            DchTok::Yyy => {
                let v = i64::from(p.year.abs() % 1000);
                push_num(&mut out, v, 3, fm);
                numeric_for_ord = Some(v);
            }
            DchTok::Yy => {
                let v = i64::from(p.year.abs() % 100);
                push_num(&mut out, v, 2, fm);
                numeric_for_ord = Some(v);
            }
            DchTok::Y => {
                let v = i64::from(p.year.abs() % 10);
                push_num(&mut out, v, 1, fm);
                numeric_for_ord = Some(v);
            }
            DchTok::Iyyy => {
                let (iy, _, _) = p.iso_year_week();
                push_num(&mut out, i64::from(iy), 4, fm);
                numeric_for_ord = Some(i64::from(iy));
            }
            DchTok::Iyy => {
                let (iy, _, _) = p.iso_year_week();
                let v = i64::from(iy.abs() % 1000);
                push_num(&mut out, v, 3, fm);
                numeric_for_ord = Some(v);
            }
            DchTok::Iy => {
                let (iy, _, _) = p.iso_year_week();
                let v = i64::from(iy.abs() % 100);
                push_num(&mut out, v, 2, fm);
                numeric_for_ord = Some(v);
            }
            DchTok::I => {
                let (iy, _, _) = p.iso_year_week();
                let v = i64::from(iy.abs() % 10);
                push_num(&mut out, v, 1, fm);
                numeric_for_ord = Some(v);
            }
            DchTok::Iw => {
                let (_, iw, _) = p.iso_year_week();
                push_num(&mut out, i64::from(iw), 2, fm);
                numeric_for_ord = Some(i64::from(iw));
            }
            DchTok::Iddd => {
                let (_, _, iddd) = p.iso_year_week();
                push_num(&mut out, i64::from(iddd), 3, fm);
                numeric_for_ord = Some(i64::from(iddd));
            }
            DchTok::Id => {
                let v = i64::from(p.iso_dow());
                push_num(&mut out, v, 1, fm);
                numeric_for_ord = Some(v);
            }
            DchTok::Mm => {
                push_num(&mut out, i64::from(p.month), 2, fm);
                numeric_for_ord = Some(i64::from(p.month));
            }
            DchTok::MonthUpper => {
                if let Some(m) = MONTHS_FULL.get(month_idx) {
                    push_padded_word(&mut out, &m.to_uppercase(), fm);
                }
            }
            DchTok::MonthCap => {
                if let Some(m) = MONTHS_FULL.get(month_idx) {
                    push_padded_word(&mut out, m, fm);
                }
            }
            DchTok::MonthLower => {
                if let Some(m) = MONTHS_FULL.get(month_idx) {
                    push_padded_word(&mut out, &m.to_lowercase(), fm);
                }
            }
            DchTok::MonUpper => {
                if let Some(m) = MONTHS_SHORT.get(month_idx) {
                    out.push_str(&m.to_uppercase());
                }
            }
            DchTok::MonCap => {
                if let Some(m) = MONTHS_SHORT.get(month_idx) {
                    out.push_str(m);
                }
            }
            DchTok::MonLower => {
                if let Some(m) = MONTHS_SHORT.get(month_idx) {
                    out.push_str(&m.to_lowercase());
                }
            }
            DchTok::RmUpper => {
                if let Some(&r) = ROMAN_MONTHS.get(month_idx) {
                    out.push_str(r);
                    if !fm {
                        for _ in r.len()..4 {
                            out.push(' ');
                        }
                    }
                }
            }
            DchTok::RmLower => {
                if let Some(&rm) = ROMAN_MONTHS.get(month_idx) {
                    let r = rm.to_lowercase();
                    out.push_str(&r);
                    if !fm {
                        for _ in r.len()..4 {
                            out.push(' ');
                        }
                    }
                }
            }
            DchTok::Ddd => {
                let v = i64::from(p.doy());
                push_num(&mut out, v, 3, fm);
                numeric_for_ord = Some(v);
            }
            DchTok::Dd => {
                push_num(&mut out, i64::from(p.day), 2, fm);
                numeric_for_ord = Some(i64::from(p.day));
            }
            DchTok::D => {
                let v = (dow_idx + 1) as i64;
                push_num(&mut out, v, 1, fm);
                numeric_for_ord = Some(v);
            }
            DchTok::DayUpper => {
                if let Some(d) = DAYS_FULL.get(dow_idx) {
                    push_padded_word(&mut out, &d.to_uppercase(), fm);
                }
            }
            DchTok::DayCap => {
                if let Some(d) = DAYS_FULL.get(dow_idx) {
                    push_padded_word(&mut out, d, fm);
                }
            }
            DchTok::DayLower => {
                if let Some(d) = DAYS_FULL.get(dow_idx) {
                    push_padded_word(&mut out, &d.to_lowercase(), fm);
                }
            }
            DchTok::DyUpper => {
                if let Some(d) = DAYS_SHORT.get(dow_idx) {
                    out.push_str(&d.to_uppercase());
                }
            }
            DchTok::DyCap => {
                if let Some(d) = DAYS_SHORT.get(dow_idx) {
                    out.push_str(d);
                }
            }
            DchTok::DyLower => {
                if let Some(d) = DAYS_SHORT.get(dow_idx) {
                    out.push_str(&d.to_lowercase());
                }
            }
            DchTok::Hh24 => {
                push_num(&mut out, i64::from(p.hour), 2, fm);
                numeric_for_ord = Some(i64::from(p.hour));
            }
            DchTok::Hh12 => {
                let h = match p.hour % 12 {
                    0 => 12,
                    v => v,
                };
                push_num(&mut out, i64::from(h), 2, fm);
                numeric_for_ord = Some(i64::from(h));
            }
            DchTok::Mi => {
                push_num(&mut out, i64::from(p.min), 2, fm);
                numeric_for_ord = Some(i64::from(p.min));
            }
            DchTok::Ss => {
                push_num(&mut out, i64::from(p.sec), 2, fm);
                numeric_for_ord = Some(i64::from(p.sec));
            }
            DchTok::Ssss => {
                let v = i64::from(p.hour * 3600 + p.min * 60 + p.sec);
                let _ = write!(out, "{v}");
                numeric_for_ord = Some(v);
            }
            DchTok::Ms => {
                let v = i64::from(p.micros / 1000);
                push_num(&mut out, v, 3, fm);
                numeric_for_ord = Some(v);
            }
            DchTok::Us => {
                push_num(&mut out, i64::from(p.micros), 6, fm);
                numeric_for_ord = Some(i64::from(p.micros));
            }
            DchTok::Ff(n) => {
                let div = 10u32.pow(6 - u32::from(n));
                let v = i64::from(p.micros / div);
                push_num(&mut out, v, usize::from(n), fm);
                numeric_for_ord = Some(v);
            }
            DchTok::AmUpper => out.push_str(if p.hour < 12 { "AM" } else { "PM" }),
            DchTok::AmLower => out.push_str(if p.hour < 12 { "am" } else { "pm" }),
            DchTok::AmDotsUpper => out.push_str(if p.hour < 12 { "A.M." } else { "P.M." }),
            DchTok::AmDotsLower => out.push_str(if p.hour < 12 { "a.m." } else { "p.m." }),
            DchTok::Q => {
                let q = i64::from((p.month - 1) / 3 + 1);
                push_num(&mut out, q, 1, fm);
                numeric_for_ord = Some(q);
            }
            DchTok::Cc => {
                let cc = i64::from((p.year - 1) / 100 + 1);
                push_num(&mut out, cc, 2, fm);
                numeric_for_ord = Some(cc);
            }
            DchTok::J => {
                let j = i64::from(p.days_since_epoch) + 2_440_588;
                let _ = write!(out, "{j}");
                numeric_for_ord = Some(j);
            }
            DchTok::Ww => {
                let ww = i64::from((p.doy() - 1) / 7 + 1);
                push_num(&mut out, ww, 2, fm);
                numeric_for_ord = Some(ww);
            }
            DchTok::W => {
                let w = i64::from((p.day - 1) / 7 + 1);
                push_num(&mut out, w, 1, fm);
                numeric_for_ord = Some(w);
            }
            DchTok::Of => {
                if let Some(off) = p.tz_offset_secs {
                    TimeZone::format_offset_pg(off, &mut out);
                }
            }
            DchTok::Tzh => {
                if let Some(off) = p.tz_offset_secs {
                    let sign = if off < 0 { '-' } else { '+' };
                    let h = off.unsigned_abs() / 3600;
                    let _ = write!(out, "{sign}{h:02}");
                }
            }
            DchTok::Tzm => {
                if let Some(off) = p.tz_offset_secs {
                    let m = (off.unsigned_abs() % 3600) / 60;
                    let _ = write!(out, "{m:02}");
                }
            }
            DchTok::TzUpper => {
                if p.tz_offset_secs.is_some() {
                    out.push_str(&p.tz_abbr.to_uppercase());
                }
            }
            DchTok::TzLower => {
                if p.tz_offset_secs.is_some() {
                    out.push_str(&p.tz_abbr.to_lowercase());
                }
            }
        }
        if let (Some(upper), Some(n)) = (ord_suffix, numeric_for_ord) {
            out.push_str(ordinal_suffix(n, upper));
        }
        if out.len() > MAX_SCALAR_STRING_BYTES {
            return Err(Error::MemoryBudgetExceeded {
                used: out.len(),
                budget: MAX_SCALAR_STRING_BYTES,
            });
        }
    }
    Ok(out)
}

fn format_interval_dch(iv: Interval, fmt: &str, rc: &dyn Resources) -> Result<String> {
    let mut guard =
        reserve_scalar_bytes(rc, fmt.len().saturating_mul(4).min(MAX_SCALAR_STRING_BYTES))?;
    let years = i64::from(iv.months() / 12);
    let months = i64::from(iv.months() % 12);
    let days = i64::from(iv.days());
    let hours = iv.micros() / 3_600_000_000;
    let rem_h = iv.micros() % 3_600_000_000;
    let mins = rem_h / 60_000_000;
    let rem_m = rem_h % 60_000_000;
    let secs = rem_m / 1_000_000;
    let us = rem_m % 1_000_000;

    let mut out = String::new();
    let bytes = fmt.as_bytes();
    let mut i = 0usize;
    let mut steps = 0u64;
    while let Some(&b) = bytes.get(i) {
        if (steps & 0xff) == 0 {
            rc.check_cancel()?;
        }
        steps = steps.wrapping_add(1);
        if b == b'"' {
            i += 1;
            while let Some(&qb) = bytes.get(i) {
                if qb == b'"' {
                    i += 1;
                    break;
                }
                if (steps & 0xff) == 0 {
                    rc.check_cancel()?;
                }
                steps = steps.wrapping_add(1);
                let Some(ch) = fmt.get(i..).and_then(|s| s.chars().next()) else {
                    break;
                };
                ensure_dch_room(out.len(), ch.len_utf8(), &mut guard)?;
                out.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }
        let mut fm = false;
        let save = i;
        while matches_ascii_ci(bytes, i, b"FM") {
            if (steps & 0xff) == 0 {
                rc.check_cancel()?;
            }
            steps = steps.wrapping_add(1);
            fm = true;
            i += 2;
        }
        let Some((tok, len)) = fmt.get(i..).and_then(match_dch_token) else {
            if i > save {
                if let Some(lit) = fmt.get(save..i) {
                    ensure_dch_room(out.len(), lit.len(), &mut guard)?;
                    out.push_str(lit);
                }
                continue;
            }
            let Some(ch) = fmt.get(i..).and_then(|s| s.chars().next()) else {
                break;
            };
            ensure_dch_room(out.len(), ch.len_utf8(), &mut guard)?;
            out.push(ch);
            i += ch.len_utf8();
            continue;
        };
        i += len;
        ensure_dch_room(out.len(), 24, &mut guard)?;
        let fmt_signed = |out: &mut String, v: i64, w: usize| {
            if v < 0 {
                out.push('-');
            }
            push_num(out, v.abs(), w, fm);
        };
        match tok {
            DchTok::Yyyy => fmt_signed(&mut out, years, 4),
            DchTok::Yyy => fmt_signed(&mut out, years % 1000, 3),
            DchTok::Yy => fmt_signed(&mut out, years % 100, 2),
            DchTok::Y => fmt_signed(&mut out, years % 10, 1),
            DchTok::Mm => fmt_signed(&mut out, months, 2),
            DchTok::Dd | DchTok::Ddd => fmt_signed(
                &mut out,
                days,
                if matches!(tok, DchTok::Ddd) { 3 } else { 2 },
            ),
            DchTok::Hh24 | DchTok::Hh12 => fmt_signed(&mut out, hours, 2),
            DchTok::Mi => fmt_signed(&mut out, mins, 2),
            DchTok::Ss => fmt_signed(&mut out, secs, 2),
            DchTok::Ms => fmt_signed(&mut out, us / 1000, 3),
            DchTok::Us => fmt_signed(&mut out, us, 6),
            DchTok::Ff(n) => {
                let div = 10i64.pow(6 - u32::from(n));
                fmt_signed(&mut out, us / div, usize::from(n));
            }
            _ => {}
        }
    }
    Ok(out)
}

struct ParsedTemporal {
    year: Option<i32>,
    month: Option<u32>,
    day: Option<u32>,
    doy: Option<u32>,
    hour: Option<u32>,
    is_pm: Option<bool>,
    min: u32,
    sec: u32,
    micros: u32,
    tz_offset_secs: Option<i32>,
}

fn read_digits(s: &str, max_len: usize) -> Option<(i32, usize)> {
    let mut n = 0i32;
    let mut count = 0usize;
    for b in s.bytes().take(max_len) {
        if !b.is_ascii_digit() {
            break;
        }
        n = n.checked_mul(10)?.checked_add(i32::from(b - b'0'))?;
        count += 1;
    }
    (count > 0).then_some((n, count))
}

fn parse_dch(input: &str, fmt: &str, rc: &dyn Resources) -> Result<ParsedTemporal> {
    let mut out = ParsedTemporal {
        year: None,
        month: None,
        day: None,
        doy: None,
        hour: None,
        is_pm: None,
        min: 0,
        sec: 0,
        micros: 0,
        tz_offset_secs: None,
    };
    let mut fi = 0usize;
    let mut si = 0usize;
    let mut steps = 0u64;
    let fbytes = fmt.as_bytes();
    let ibytes = input.as_bytes();
    let mut fx = false;
    let mut tzh_sign = 1i32;
    let mut tzh_val: Option<i32> = None;
    let mut tzm_val: Option<i32> = None;

    while let Some(&fb) = fbytes.get(fi) {
        if (steps & 0xff) == 0 {
            rc.check_cancel()?;
        }
        steps = steps.wrapping_add(1);
        if fb == b'"' {
            fi += 1;
            while let Some(&qb) = fbytes.get(fi) {
                if qb == b'"' {
                    fi += 1;
                    break;
                }
                if (steps & 0xff) == 0 {
                    rc.check_cancel()?;
                }
                steps = steps.wrapping_add(1);
                let Some(ch) = fmt.get(fi..).and_then(|s| s.chars().next()) else {
                    break;
                };
                fi += ch.len_utf8();
                if input.get(si..).is_some_and(|s| s.starts_with(ch)) {
                    si += ch.len_utf8();
                } else if fx {
                    return Err(dt_err("input does not match FX format literal"));
                }
            }
            continue;
        }
        if matches_ascii_ci(fbytes, fi, b"FX") {
            fx = true;
            fi += 2;
            continue;
        }
        if matches_ascii_ci(fbytes, fi, b"FM") || matches_ascii_ci(fbytes, fi, b"TM") {
            fi += 2;
            continue;
        }
        let Some((tok, len)) = fmt.get(fi..).and_then(match_dch_token) else {
            let Some(fch) = fmt.get(fi..).and_then(|s| s.chars().next()) else {
                break;
            };
            fi += fch.len_utf8();
            if fx {
                if input.get(si..).is_some_and(|s| s.starts_with(fch)) {
                    si += fch.len_utf8();
                } else {
                    return Err(dt_err("input does not match FX format string"));
                }
            } else if fch.is_ascii_whitespace() {
                while ibytes.get(si).is_some_and(u8::is_ascii_whitespace) {
                    if (steps & 0xff) == 0 {
                        rc.check_cancel()?;
                    }
                    steps = steps.wrapping_add(1);
                    si += 1;
                }
            } else if si < input.len() {
                while ibytes.get(si).is_some_and(u8::is_ascii_whitespace) {
                    if (steps & 0xff) == 0 {
                        rc.check_cancel()?;
                    }
                    steps = steps.wrapping_add(1);
                    si += 1;
                }
                if ibytes.get(si).is_some_and(|b| !b.is_ascii_alphanumeric())
                    && let Some(sch) = input.get(si..).and_then(|s| s.chars().next())
                {
                    si += sch.len_utf8();
                }
            }
            continue;
        };
        fi += len;
        if !fx {
            while ibytes.get(si).is_some_and(u8::is_ascii_whitespace) {
                if (steps & 0xff) == 0 {
                    rc.check_cancel()?;
                }
                steps = steps.wrapping_add(1);
                si += 1;
            }
        }
        let rest = input.get(si..).unwrap_or("");
        let rest_bytes = rest.as_bytes();
        match tok {
            DchTok::Yyyy => {
                let (v, n) = read_digits(rest, 4).ok_or_else(|| dt_err("invalid YYYY value"))?;
                if fx && n != 4 {
                    return Err(dt_err("YYYY requires 4 digits in FX mode"));
                }
                out.year = Some(v);
                si += n;
            }
            DchTok::Yy => {
                let (v, n) = read_digits(rest, 2).ok_or_else(|| dt_err("invalid YY value"))?;
                if fx && n != 2 {
                    return Err(dt_err("YY requires 2 digits in FX mode"));
                }
                out.year = Some(if v >= 70 { 1900 + v } else { 2000 + v });
                si += n;
            }
            DchTok::Mm => {
                let (v, n) = read_digits(rest, 2).ok_or_else(|| dt_err("invalid MM value"))?;
                if fx && n != 2 {
                    return Err(dt_err("MM requires 2 digits in FX mode"));
                }
                out.month = Some(v as u32);
                si += n;
            }
            DchTok::MonthUpper | DchTok::MonthCap | DchTok::MonthLower => {
                let mut hit = None;
                for (idx, name) in MONTHS_FULL.iter().enumerate() {
                    if matches_ascii_ci(rest_bytes, 0, name.as_bytes()) {
                        hit = Some((idx as u32 + 1, name.len()));
                        break;
                    }
                }
                let (m, n) = hit.ok_or_else(|| dt_err("invalid month name"))?;
                out.month = Some(m);
                si += n;
            }
            DchTok::MonUpper | DchTok::MonCap | DchTok::MonLower => {
                let mut hit = None;
                for (idx, name) in MONTHS_SHORT.iter().enumerate() {
                    if matches_ascii_ci(rest_bytes, 0, name.as_bytes()) {
                        hit = Some((idx as u32 + 1, name.len()));
                        break;
                    }
                }
                let (m, n) = hit.ok_or_else(|| dt_err("invalid short month name"))?;
                out.month = Some(m);
                si += n;
            }
            DchTok::Dd => {
                let (v, n) = read_digits(rest, 2).ok_or_else(|| dt_err("invalid DD value"))?;
                if fx && n != 2 {
                    return Err(dt_err("DD requires 2 digits in FX mode"));
                }
                out.day = Some(v as u32);
                si += n;
            }
            DchTok::Ddd => {
                let (v, n) = read_digits(rest, 3).ok_or_else(|| dt_err("invalid DDD value"))?;
                out.doy = Some(v as u32);
                si += n;
            }
            DchTok::Hh24 => {
                let (v, n) = read_digits(rest, 2).ok_or_else(|| dt_err("invalid HH24 value"))?;
                if !(0..=23).contains(&v) {
                    return Err(Error::DatetimeFieldOverflow {
                        message: format!("hour {v} is out of range"),
                    });
                }
                out.hour = Some(v as u32);
                si += n;
            }
            DchTok::Hh12 => {
                let (v, n) = read_digits(rest, 2).ok_or_else(|| dt_err("invalid HH12 value"))?;
                if !(1..=12).contains(&v) {
                    return Err(Error::DatetimeFieldOverflow {
                        message: format!("12-hour value {v} is out of range"),
                    });
                }
                out.hour = Some(v as u32);
                si += n;
            }
            DchTok::Mi => {
                let (v, n) = read_digits(rest, 2).ok_or_else(|| dt_err("invalid MI value"))?;
                if !(0..=59).contains(&v) {
                    return Err(Error::DatetimeFieldOverflow {
                        message: format!("minute {v} is out of range"),
                    });
                }
                out.min = v as u32;
                si += n;
            }
            DchTok::Ss => {
                let (v, n) = read_digits(rest, 2).ok_or_else(|| dt_err("invalid SS value"))?;
                if !(0..=59).contains(&v) {
                    return Err(Error::DatetimeFieldOverflow {
                        message: format!("second {v} is out of range"),
                    });
                }
                out.sec = v as u32;
                si += n;
            }
            DchTok::Ms => {
                let (v, n) = read_digits(rest, 3).ok_or_else(|| dt_err("invalid MS value"))?;
                let scale = 10u32.pow(3 - n as u32);
                out.micros = (v as u32) * scale * 1000;
                si += n;
            }
            DchTok::Us => {
                let (v, n) = read_digits(rest, 6).ok_or_else(|| dt_err("invalid US value"))?;
                let scale = 10u32.pow(6 - n as u32);
                out.micros = (v as u32) * scale;
                si += n;
            }
            DchTok::Ff(k) => {
                let (v, n) = read_digits(rest, usize::from(k))
                    .ok_or_else(|| dt_err("invalid fractional second value"))?;
                let scale = 10u32.pow(6 - n as u32);
                out.micros = (v as u32) * scale;
                si += n;
            }
            DchTok::AmUpper | DchTok::AmLower => {
                if matches_ascii_ci(rest_bytes, 0, b"AM") {
                    out.is_pm = Some(false);
                    si += 2;
                } else if matches_ascii_ci(rest_bytes, 0, b"PM") {
                    out.is_pm = Some(true);
                    si += 2;
                } else {
                    return Err(dt_err("invalid AM/PM indicator"));
                }
            }
            DchTok::AmDotsUpper | DchTok::AmDotsLower => {
                if matches_ascii_ci(rest_bytes, 0, b"A.M.") {
                    out.is_pm = Some(false);
                    si += 4;
                } else if matches_ascii_ci(rest_bytes, 0, b"P.M.") {
                    out.is_pm = Some(true);
                    si += 4;
                } else {
                    return Err(dt_err("invalid A.M./P.M. indicator"));
                }
            }
            DchTok::Tzh => {
                let (sign, adv) = match rest_bytes.first() {
                    Some(b'+') => (1, 1),
                    Some(b'-') => (-1, 1),
                    _ => (1, 0),
                };
                let (h, n) = rest
                    .get(adv..)
                    .and_then(|s| read_digits(s, 2))
                    .ok_or_else(|| dt_err("invalid TZH"))?;
                tzh_sign = sign;
                tzh_val = Some(h);
                si += adv + n;
            }
            DchTok::Tzm => {
                let (m, n) = read_digits(rest, 2).ok_or_else(|| dt_err("invalid TZM"))?;
                tzm_val = Some(m);
                si += n;
            }
            DchTok::Of => {
                let (sign, adv) = match rest_bytes.first() {
                    Some(b'+') => (1, 1),
                    Some(b'-') => (-1, 1),
                    _ => return Err(dt_err("invalid OF timezone offset")),
                };
                let (h, hn) = rest
                    .get(adv..)
                    .and_then(|s| read_digits(s, 2))
                    .ok_or_else(|| dt_err("invalid OF"))?;
                let mut cur = adv + hn;
                let mut m = 0i32;
                if rest_bytes.get(cur) == Some(&b':') {
                    cur += 1;
                    let (mv, mn) = rest
                        .get(cur..)
                        .and_then(|s| read_digits(s, 2))
                        .ok_or_else(|| dt_err("invalid OF minutes"))?;
                    m = mv;
                    cur += mn;
                }
                out.tz_offset_secs = Some(sign * (h * 3600 + m * 60));
                si += cur;
            }
            _ => return Err(dt_err("unsupported format token in TO_DATE/TO_TIMESTAMP")),
        }
    }
    if let Some(h) = tzh_val {
        let m = tzm_val.unwrap_or(0);
        out.tz_offset_secs = Some(tzh_sign * (h * 3600 + m * 60));
    }
    Ok(out)
}

fn resolve_date(p: &ParsedTemporal) -> Result<Date> {
    let y = p.year.unwrap_or(1);
    if let Some(doy) = p.doy {
        let jan1 = Date::from_ymd(y, 1, 1)?;
        if doy == 0 || doy > 366 {
            return Err(Error::DatetimeFieldOverflow {
                message: format!("day of year {doy} out of range"),
            });
        }
        return Date::from_days(jan1.days() + (doy as i32) - 1);
    }
    Date::from_ymd(y, p.month.unwrap_or(1), p.day.unwrap_or(1))
}

fn eval_to_date(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    let [arg0, arg1] = args else {
        return Err(invalid("TO_DATE requires exactly 2 arguments"));
    };
    let (Value::Text(s), Value::Text(fmt)) = (arg0, arg1) else {
        if matches!(arg0, Value::Null) || matches!(arg1, Value::Null) {
            return Ok(Value::Null);
        }
        return Err(invalid("TO_DATE requires text arguments"));
    };
    let parsed = parse_dch(s, fmt, rc)?;
    Ok(Value::from_date(resolve_date(&parsed)?))
}

fn eval_to_timestamp(args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if let [arg0] = args {
        if matches!(arg0, Value::Null) {
            return Ok(Value::Null);
        }
        let Some(secs) = arg0.numeric_to_f64() else {
            return Err(invalid(format!(
                "TO_TIMESTAMP(epoch) requires numeric argument, found {:?}",
                value_data_type(arg0)
            )));
        };
        if !secs.is_finite() {
            return Err(Error::DatetimeFieldOverflow {
                message: "timestamp out of range".to_owned(),
            });
        }
        #[allow(clippy::cast_possible_truncation)]
        let micros = (secs * 1_000_000.0).round() as i64;
        let ts = TimestampMicros::from_micros(micros)?;
        return Ok(Value::from_timestamp(ts, true));
    }
    let [arg0, arg1] = args else {
        return Err(invalid("TO_TIMESTAMP requires 1 or 2 arguments"));
    };
    if matches!(arg0, Value::Null) || matches!(arg1, Value::Null) {
        return Ok(Value::Null);
    }
    let (Value::Text(s), Value::Text(fmt)) = (arg0, arg1) else {
        return Err(invalid("TO_TIMESTAMP(text, text) requires text arguments"));
    };
    let parsed = parse_dch(s, fmt, rc)?;
    let d = resolve_date(&parsed)?;
    let mut hour = parsed.hour.unwrap_or(0);
    if let Some(is_pm) = parsed.is_pm {
        if hour == 12 {
            hour = if is_pm { 12 } else { 0 };
        } else if is_pm {
            hour += 12;
        }
    }
    let local_us = i64::from(d.days())
        .checked_mul(86_400_000_000)
        .and_then(|x| x.checked_add(i64::from(hour) * 3_600_000_000))
        .and_then(|x| x.checked_add(i64::from(parsed.min) * 60_000_000))
        .and_then(|x| x.checked_add(i64::from(parsed.sec) * 1_000_000))
        .and_then(|x| x.checked_add(i64::from(parsed.micros)))
        .ok_or_else(|| Error::DatetimeFieldOverflow {
            message: "timestamp out of range".to_owned(),
        })?;
    let local_ts = TimestampMicros::from_micros(local_us)?;
    let utc_ts = if let Some(off) = parsed.tz_offset_secs {
        let adjusted = local_ts
            .micros()
            .checked_sub(i64::from(off) * 1_000_000)
            .ok_or_else(|| Error::DatetimeFieldOverflow {
                message: "timestamp out of range".to_owned(),
            })?;
        TimestampMicros::from_micros(adjusted)?
    } else {
        rc.time_zone().local_to_utc(local_ts)?
    };
    Ok(Value::from_timestamp(utc_ts, true))
}
