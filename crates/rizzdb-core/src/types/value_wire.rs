//! [`Value`] PostgreSQL text/binary encoding, physical mapping, and SQL ordering/hashing (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::error::{Error, Result};
use crate::value::{F64, Value};

#[cfg(doc)]
use super::TypeKind;
use super::avg::{canonical_dec_to_f64, cmp_decimal_f64, cmp_i64_f64};
use super::temporal::MICROS_PER_DAY;
use super::{
    DataType, Date, Decimal, MAX_NARROW_DECIMAL_PRECISION, Physical, PhysicalType, TimeMicros,
    TimestampMicros, format_pg_f32, format_pg_f64, format_uuid_bytes, i128_to_uuid, uuid_to_i128,
};

pub(super) fn hex_nibble(b: u8) -> Option<u8> {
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
    /// Static variant name of `self` for zero-allocation type-mismatch errors (`docs/internals/crates-and-errors.md`).
    #[inline]
    #[must_use]
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Value::Null => "Null",
            Value::Bool(_) => "Bool",
            Value::Int16(_) => "Int16",
            Value::Int32(_) => "Int32",
            Value::Int64(_) => "Int64",
            Value::Float32(_) => "Float32",
            Value::Float64(_) => "Float64",
            Value::Decimal(_) => "Decimal",
            Value::Text(_) => "Text",
            Value::Bytes(_) => "Bytes",
            Value::Uuid(_) => "Uuid",
            Value::Json(_) => "Json",
            Value::Date(_) => "Date",
            Value::Timestamp(_) => "Timestamp",
            Value::Timestamptz(_) => "Timestamptz",
            Value::Interval(_) => "Interval",
            Value::Time(_) => "Time",
            Value::Enum(_) => "Enum",
            Value::Array(_) => "Array",
        }
    }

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

    /// Returns the inner [`Date`] when `self` is a `DATE` value (`docs/internals/sql-and-types.md`).
    #[inline]
    pub const fn as_date(&self) -> Option<super::Date> {
        match self {
            Value::Date(d) => Some(*d),
            _ => None,
        }
    }

    /// Returns `(micros, with_time_zone)` when `self` is a `TIMESTAMP` or `TIMESTAMPTZ` value
    /// (`docs/internals/sql-and-types.md`).
    #[inline]
    pub const fn as_timestamp_micros(&self) -> Option<(super::TimestampMicros, bool)> {
        match self {
            Value::Timestamp(t) => Some((*t, false)),
            Value::Timestamptz(t) => Some((*t, true)),
            _ => None,
        }
    }

    /// Returns the inner [`super::TimeMicros`] when `self` is a `TIME` value (`docs/internals/sql-and-types.md`).
    #[inline]
    pub const fn as_time_micros(&self) -> Option<super::TimeMicros> {
        match self {
            Value::Time(t) => Some(*t),
            _ => None,
        }
    }

    /// Returns the inner [`super::Interval`] when `self` is an `INTERVAL` value (`docs/internals/sql-and-types.md`).
    #[inline]
    pub const fn as_interval(&self) -> Option<super::Interval> {
        match self {
            Value::Interval(iv) => Some(*iv),
            _ => None,
        }
    }

    /// Constructs a `DATE` [`Value`] (`docs/internals/sql-and-types.md`).
    #[inline]
    #[must_use]
    pub const fn from_date(d: super::Date) -> Self {
        Self::Date(d)
    }

    /// Constructs a `TIMESTAMP` or `TIMESTAMPTZ` [`Value`] (`docs/internals/sql-and-types.md`).
    #[inline]
    #[must_use]
    pub const fn from_timestamp(t: super::TimestampMicros, with_tz: bool) -> Self {
        if with_tz {
            Self::Timestamptz(t)
        } else {
            Self::Timestamp(t)
        }
    }

    /// Constructs an `INTERVAL` [`Value`] (`docs/internals/sql-and-types.md`).
    #[inline]
    #[must_use]
    pub const fn from_interval(iv: super::Interval) -> Self {
        Self::Interval(iv)
    }

    /// Formats a timestamp value in PostgreSQL `timestamptz` text form in `tz` (`docs/internals/sql-and-types.md`).
    #[inline]
    pub fn format_pg_tz_str_in(&self, tz: &super::TimeZone) -> Option<String> {
        match self {
            Value::Timestamp(t) | Value::Timestamptz(t) => Some(t.format_pg_tz_in(tz)),
            _ => None,
        }
    }

    /// Formats a timestamp value in PostgreSQL UTC `timestamptz` text form (`...+00`).
    #[inline]
    pub fn format_pg_tz_str(&self) -> Option<String> {
        self.format_pg_tz_str_in(&super::TimeZone::UTC)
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

    /// Formats `self` in PostgreSQL v3 text wire format in `tz` (`None` for SQL `NULL`; `docs/internals/sql-and-types.md`).
    pub fn pg_text_in_tz(&self, tz: &super::TimeZone) -> Option<String> {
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
            Value::Timestamptz(t) => Some(t.format_pg_tz_in(tz)),
            Value::Interval(iv) => Some(iv.format_pg()),
            Value::Time(t) => Some(t.format_pg()),
            Value::Bytes(b) => Some(bytes_to_pg_hex(b)),
            Value::Uuid(b) => Some(format_uuid_bytes(b)),
            Value::Enum(ev) => Some(format!("enum({}:{})", ev.type_id.get(), ev.sort_order)),
            Value::Array(a) => Some(a.format_pg_text_in_tz(tz)),
        }
    }

    /// Formats `self` in PostgreSQL v3 text wire format in `tz`, resolving [`Value::Enum`] and
    /// enum-array labels via `enums` (`docs/internals/sql-and-types.md`), failing closed with
    /// [`Error::InvalidValue`] if an enum label cannot be resolved.
    pub fn try_pg_text_with_enums(
        &self,
        tz: &super::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Result<Option<String>> {
        match self {
            Value::Enum(ev) => enums(ev.type_id)
                .and_then(|def| def.label_of(ev.sort_order).map(str::to_owned))
                .map(Some)
                .ok_or_else(|| crate::value::missing_enum_error(*ev)),
            Value::Array(a) => a.try_format_pg_text_with_enums(tz, enums).map(Some),
            _ => Ok(self.pg_text_in_tz(tz)),
        }
    }

    /// Formats `self` in PostgreSQL v3 text wire format in `tz`, resolving [`Value::Enum`] and
    /// enum-array labels via `enums` (`docs/internals/sql-and-types.md`).
    pub fn pg_text_with_enums(
        &self,
        tz: &super::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Option<String> {
        match self {
            Value::Enum(ev) => Some(
                enums(ev.type_id)
                    .and_then(|def| def.label_of(ev.sort_order).map(str::to_owned))
                    .unwrap_or_else(|| format!("enum({}:{})", ev.type_id.get(), ev.sort_order)),
            ),
            Value::Array(a) => Some(a.format_pg_text_with_enums(tz, enums)),
            _ => self.pg_text_in_tz(tz),
        }
    }

    /// Formats `self` in PostgreSQL v3 text wire format (`None` for SQL `NULL`).
    pub fn pg_text(&self) -> Option<String> {
        self.pg_text_in_tz(&super::TimeZone::UTC)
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
            Value::Interval(iv) => format!("INTERVAL '{}'", iv.format_pg()),
            Value::Time(t) => format!("TIME '{}'", t.format_pg()),
            Value::Bytes(b) => format!("'{}'", bytes_to_pg_hex(b)),
            Value::Uuid(b) => format!("'{}'::uuid", format_uuid_bytes(b)),
            Value::Enum(ev) => format!("enum({}:{})", ev.type_id.get(), ev.sort_order),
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
            Value::Time(t) => Some(t.micros().to_be_bytes().to_vec()),
            Value::Interval(iv) => Some(iv.to_pg_binary().to_vec()),
            Value::Decimal(d) => {
                let mut buf = Vec::with_capacity(28);
                d.write_pg_binary(&mut buf);
                Some(buf)
            }
            Value::Enum(ev) => {
                Some(format!("enum({}:{})", ev.type_id.get(), ev.sort_order).into_bytes())
            }
            Value::Array(a) => {
                let mut buf = Vec::new();
                a.encode_pg_binary(a.elem_type().to_data_type(), &mut buf)
                    .ok()?;
                Some(buf)
            }
        }
    }

    /// Appends `self` in PostgreSQL v3 text wire format in `tz` to `out`, returning `false` for
    /// SQL `NULL` (`docs/internals/sql-and-types.md`).
    pub fn write_pg_text_in_tz(&self, tz: &super::TimeZone, out: &mut Vec<u8>) -> bool {
        struct VecFmt<'a>(&'a mut Vec<u8>);
        impl core::fmt::Write for VecFmt<'_> {
            #[inline]
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                self.0.extend_from_slice(s.as_bytes());
                Ok(())
            }
        }
        use core::fmt::Write as _;
        match self {
            Value::Null => return false,
            Value::Bool(true) => out.push(b't'),
            Value::Bool(false) => out.push(b'f'),
            Value::Int16(n) => {
                let _ = write!(VecFmt(out), "{n}");
            }
            Value::Int32(n) => {
                let _ = write!(VecFmt(out), "{n}");
            }
            Value::Int64(n) => {
                let _ = write!(VecFmt(out), "{n}");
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
                let _ = write!(VecFmt(out), "{d}");
            }
            Value::Date(d) => {
                let _ = write!(VecFmt(out), "{d}");
            }
            Value::Timestamp(t) => {
                out.extend_from_slice(t.format_pg().as_bytes());
            }
            Value::Timestamptz(t) => {
                out.extend_from_slice(t.format_pg_tz_in(tz).as_bytes());
            }
            Value::Interval(iv) => {
                out.extend_from_slice(iv.format_pg().as_bytes());
            }
            Value::Time(t) => {
                out.extend_from_slice(t.format_pg().as_bytes());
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
            Value::Enum(ev) => {
                let _ = write!(VecFmt(out), "enum({}:{})", ev.type_id.get(), ev.sort_order);
            }
            Value::Array(a) => {
                out.extend_from_slice(a.format_pg_text_in_tz(tz).as_bytes());
            }
        }
        true
    }

    /// Appends `self` in PostgreSQL v3 text wire format to `out`, returning `false` for SQL `NULL`.
    pub fn write_pg_text(&self, out: &mut Vec<u8>) -> bool {
        self.write_pg_text_in_tz(&super::TimeZone::UTC, out)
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
            Value::Time(t) => out.extend_from_slice(&t.micros().to_be_bytes()),
            Value::Interval(iv) => out.extend_from_slice(&iv.to_pg_binary()),
            Value::Decimal(d) => d.write_pg_binary(out),
            Value::Enum(ev) => {
                out.extend_from_slice(
                    format!("enum({}:{})", ev.type_id.get(), ev.sort_order).as_bytes(),
                );
            }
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

    /// Appends `self` in PostgreSQL v3 text wire format in `tz` with enum catalog lookup
    /// (`docs/internals/sql-and-types.md`), returning `Ok(false)` for SQL `NULL` and failing
    /// closed with [`Error::InvalidValue`] if an enum definition or label is missing.
    pub fn try_write_pg_text_with_enums(
        &self,
        tz: &super::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        match self {
            Value::Null => Ok(false),
            Value::Enum(ev) => {
                let def = enums(ev.type_id).ok_or_else(|| crate::value::missing_enum_error(*ev))?;
                let lbl = def
                    .label_of(ev.sort_order)
                    .ok_or_else(|| crate::value::missing_enum_error(*ev))?;
                out.extend_from_slice(lbl.as_bytes());
                Ok(true)
            }
            Value::Array(a) => {
                let formatted = a.try_format_pg_text_with_enums(tz, enums)?;
                out.extend_from_slice(formatted.as_bytes());
                Ok(true)
            }
            _ => Ok(self.write_pg_text_in_tz(tz, out)),
        }
    }

    /// Appends `self` in PostgreSQL v3 text wire format in `tz` with enum catalog lookup
    /// (`docs/internals/sql-and-types.md`), returning `false` for SQL `NULL`.
    pub fn write_pg_text_with_enums(
        &self,
        tz: &super::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
        out: &mut Vec<u8>,
    ) -> bool {
        match self {
            Value::Null => false,
            Value::Enum(ev) => {
                if let Some(def) = enums(ev.type_id)
                    && let Some(lbl) = def.label_of(ev.sort_order)
                {
                    out.extend_from_slice(lbl.as_bytes());
                } else {
                    out.extend_from_slice(
                        format!("enum({}:{})", ev.type_id.get(), ev.sort_order).as_bytes(),
                    );
                }
                true
            }
            Value::Array(a) => {
                out.extend_from_slice(a.format_pg_text_with_enums(tz, enums).as_bytes());
                true
            }
            _ => self.write_pg_text_in_tz(tz, out),
        }
    }

    /// Appends `self` in PostgreSQL v3 binary wire format with enum catalog lookup (`docs/internals/sql-and-types.md`),
    /// returning `Ok(false)` for SQL `NULL` and failing closed with [`Error::InvalidValue`] if an
    /// enum definition or label is missing.
    pub fn try_write_pg_binary_with_enums(
        &self,
        enums: crate::ctx::EnumLookup<'_>,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        match self {
            Value::Null => Ok(false),
            Value::Enum(ev) => {
                let def = enums(ev.type_id).ok_or_else(|| crate::value::missing_enum_error(*ev))?;
                let lbl = def
                    .label_of(ev.sort_order)
                    .ok_or_else(|| crate::value::missing_enum_error(*ev))?;
                out.extend_from_slice(lbl.as_bytes());
                Ok(true)
            }
            Value::Array(a) => {
                let start = out.len();
                if let Err(e) =
                    a.encode_pg_binary_with_enums(a.elem_type().to_data_type(), enums, out)
                {
                    out.truncate(start);
                    return Err(e);
                }
                Ok(true)
            }
            _ => Ok(self.write_pg_binary(out)),
        }
    }

    /// Appends `self` in PostgreSQL v3 binary wire format with enum catalog lookup (`docs/internals/sql-and-types.md`),
    /// returning `false` for SQL `NULL`.
    pub fn write_pg_binary_with_enums(
        &self,
        enums: crate::ctx::EnumLookup<'_>,
        out: &mut Vec<u8>,
    ) -> bool {
        match self {
            Value::Null => false,
            Value::Enum(ev) => {
                if let Some(def) = enums(ev.type_id)
                    && let Some(lbl) = def.label_of(ev.sort_order)
                {
                    out.extend_from_slice(lbl.as_bytes());
                } else {
                    out.extend_from_slice(
                        format!("enum({}:{})", ev.type_id.get(), ev.sort_order).as_bytes(),
                    );
                }
                true
            }
            Value::Array(a) => {
                let start = out.len();
                if a.encode_pg_binary_with_enums(a.elem_type().to_data_type(), enums, out)
                    .is_err()
                {
                    out.truncate(start);
                    return false;
                }
                true
            }
            _ => self.write_pg_binary(out),
        }
    }

    /// The borrowed physical value (docs/internals/sql-and-types.md): decimals whose units fit in `i64` yield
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
            Value::Time(t) => Physical::I64(t.0),
            Value::Enum(ev) => Physical::I64(ev.sort_order),
            Value::Interval(iv) => Physical::Interval(*iv),
            Value::Bytes(b) => Physical::Bytes(b),
            Value::Uuid(b) => Physical::I128(uuid_to_i128(*b)),
            Value::Array(a) => Physical::Array(a),
        }
    }

    /// The borrowed physical value matching column type `t` (`docs/internals/sql-and-types.md`): widens `Physical::I64`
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
            (DataType::Time, Physical::I64(us)) => {
                debug_assert!(TimeMicros::from_micros(us).is_ok(), "time in range");
                Value::Time(TimeMicros(us))
            }
            (DataType::Enum(id), Physical::I64(sort_order)) => Value::enum_val(id, sort_order),
            (DataType::Interval, Physical::Interval(iv)) => Value::Interval(iv),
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
            (DataType::Time, Physical::I64(us)) => Value::Time(TimeMicros::from_micros(us).ok()?),
            (DataType::Enum(id), Physical::I64(sort_order)) => Value::enum_val(id, sort_order),
            (DataType::Interval, Physical::Interval(iv)) => Value::Interval(iv),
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
    /// `timestamp'2024-10-04T12:00:00'`, `timestamptz'2024-10-04 12:00:00+00'`,
    /// `interval'1 day'`, `time'12:00:00'`, `bytes'\x...'`, `uuid'...'`, `array'{...}'`.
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
            Value::Interval(iv) => format!("interval'{}'", iv.format_pg()),
            Value::Time(t) => format!("time'{}'", t.format_pg()),
            Value::Bytes(b) => format!("bytes'{}'", bytes_to_pg_hex(b)),
            Value::Uuid(b) => format!("uuid'{}'", format_uuid_bytes(b)),
            Value::Enum(ev) => format!("enum({}:{})", ev.type_id.get(), ev.sort_order),
            Value::Array(a) => format!("array'{}'", a.format_pg_text()),
        }
    }

    /// Formats this value as a PostgreSQL-compatible SQL literal (with doubled single quotes)
    /// into `out` (`docs/internals/sql-and-types.md`, `docs/internals/indexes-and-segments.md`).
    pub fn write_sql_literal(&self, out: &mut String) {
        self.write_sql_literal_with_enums(out, &|_| None);
    }

    /// Formats this value as a PostgreSQL-compatible SQL literal (with doubled single quotes)
    /// into `out`, resolving user-defined `ENUM` labels and type names via `enums` (`docs/internals/sql-and-types.md`,
    /// `docs/internals/sql-and-types.md`, `docs/internals/indexes-and-segments.md`).
    pub fn write_sql_literal_with_enums(
        &self,
        out: &mut String,
        enums: crate::ctx::EnumLookup<'_>,
    ) {
        use core::fmt::Write as _;
        let push_quoted = |s: &str, buf: &mut String| {
            buf.push('\'');
            for ch in s.chars() {
                if ch == '\'' {
                    buf.push_str("''");
                } else {
                    buf.push(ch);
                }
            }
            buf.push('\'');
        };
        match self {
            Value::Null => out.push_str("NULL"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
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
                let x = f.get();
                if x.is_finite() {
                    let as_i32 = x as i32;
                    if (-16_777_216.0..=16_777_216.0).contains(&x)
                        && (as_i32 as f32) == x
                        && (as_i32 != 0 || !x.is_sign_negative())
                    {
                        let _ = write!(out, "({as_i32})::real");
                    } else {
                        let _ = write!(out, "({x:?})::real");
                    }
                } else {
                    push_quoted(&format!("{x}"), out);
                    out.push_str("::real");
                }
            }
            Value::Float64(f) => {
                let x = f.get();
                if x.is_finite() {
                    let as_i64 = x as i64;
                    if (-9_007_199_254_740_992.0..=9_007_199_254_740_992.0).contains(&x)
                        && (as_i64 as f64) == x
                        && (as_i64 != 0 || !x.is_sign_negative())
                    {
                        let _ = write!(out, "({as_i64})::double precision");
                    } else {
                        let _ = write!(out, "({x:?})::double precision");
                    }
                } else {
                    push_quoted(&format!("{x}"), out);
                    out.push_str("::double precision");
                }
            }
            Value::Decimal(d) => {
                if d.scale() == 0 {
                    let _ = write!(out, "{d}e0");
                } else {
                    let _ = write!(out, "{d}");
                }
            }
            Value::Text(s) => push_quoted(s, out),
            Value::Bytes(b) => {
                out.push_str("'\\x");
                for byte in b.as_ref() {
                    let _ = write!(out, "{byte:02x}");
                }
                out.push_str("'::bytea");
            }
            Value::Date(d) => {
                out.push_str("DATE ");
                push_quoted(&format!("{d}"), out);
            }
            Value::Time(t) => {
                out.push_str("TIME ");
                push_quoted(&format!("{t}"), out);
            }
            Value::Timestamp(ts) => {
                out.push_str("TIMESTAMP ");
                push_quoted(&format!("{ts}"), out);
            }
            Value::Timestamptz(ts) => {
                out.push_str("TIMESTAMPTZ ");
                push_quoted(&ts.format_pg_tz(), out);
            }
            Value::Interval(iv) => {
                out.push_str("INTERVAL ");
                push_quoted(&format!("{iv}"), out);
            }
            Value::Uuid(u) => {
                push_quoted(&format_uuid_bytes(u), out);
                out.push_str("::uuid");
            }
            Value::Json(j) => {
                push_quoted(j.as_str(), out);
                out.push_str("::jsonb");
            }
            Value::Enum(e) => {
                if let Some(def) = enums(e.type_id)
                    && let Some(label) = def.label_of(e.sort_order)
                {
                    push_quoted(label, out);
                    out.push_str("::");
                    out.push_str(&def.qualified_sql_name());
                } else {
                    let _ = write!(out, "/*enum({}:{})*/NULL", e.type_id.get(), e.sort_order);
                }
            }
            Value::Array(a) => {
                if let super::ArrayElemType::Enum(enum_id) = a.elem_type()
                    && let Some(def) = enums(enum_id)
                {
                    push_quoted(
                        &a.format_pg_text_with_enums(&super::TimeZone::UTC, enums),
                        out,
                    );
                    out.push_str("::");
                    out.push_str(&def.qualified_sql_name());
                    out.push_str("[]");
                } else if matches!(a.elem_type(), super::ArrayElemType::Decimal { .. }) {
                    // ArrayElemType::Decimal uses sentinel (38, 0) for unbounded numeric arrays;
                    // emit unbounded ::NUMERIC[] so fractional scales are preserved on re-bind.
                    push_quoted(&a.format_pg_text(), out);
                    out.push_str("::NUMERIC[]");
                } else {
                    push_quoted(&a.format_pg_text(), out);
                    out.push_str("::");
                    DataType::Array(a.elem_type()).write_sql_type_with_enums(enums, out);
                }
            }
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

    /// Wraps an already-validated [`Decimal`] in a [`Value`] (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub const fn from_decimal(d: Decimal) -> Value {
        Value::Decimal(d)
    }

    /// Converts a `Decimal` or integer [`Value`] to an exact [`Decimal`] (`docs/internals/sql-and-types.md`).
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

    /// Parses an untyped SQL fixed-point decimal literal into `Value::Decimal` (`docs/internals/sql-and-types.md`).
    pub fn parse_decimal_untyped(text: &str) -> Result<Value> {
        Decimal::parse_untyped(text).map(Value::Decimal)
    }

    /// Parses an untyped SQL fixed-point decimal literal with optional negation (`docs/internals/sql-and-types.md`).
    pub fn parse_decimal_untyped_signed(text: &str, negate: bool) -> Result<Value> {
        Decimal::parse_untyped_signed(text, negate).map(Value::Decimal)
    }

    /// Exact same-type literal equality for structural index-expression matching (`docs/internals/sql-and-types.md`,
    /// `docs/internals/indexes-and-segments.md`). Cross-type literals (`Int64(2)` vs `Decimal(2.0)`, `Int32(2)` vs `Int64(2)`)
    /// and `Decimal` literals with distinct display scales (`1.0` vs `1.00`) never compare equal,
    /// preventing false matches on scale-sensitive expressions such as `s || 1.0` vs `s || 1.00`.
    #[must_use]
    pub fn exact_literal_eq(&self, other: &Self) -> bool {
        self == other
    }

    /// Whether `self` is a `Decimal`, `Float32`, or `Float64` literal (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub const fn is_decimal_or_float(&self) -> bool {
        matches!(
            self,
            Value::Decimal(_) | Value::Float32(_) | Value::Float64(_)
        )
    }

    /// Exact literal comparison for 3VL implication (`e op1 c1 => e op2 c2`) where subject
    /// expression types are already proven equal (`docs/internals/sql-and-types.md`, `docs/internals/indexes-and-segments.md`).
    ///
    /// Returns `None` for `NULL`, any `NaN`, incompatible types, any cross-family numeric pair
    /// across `{Int*}`, `{Decimal}`, and `{Float*}`, `(Decimal, Decimal)` pairs whose exact order
    /// disagrees with `f64` rounding (protecting `Float32`/`Float64` subjects), and timezone-
    /// dependent temporal cross-type pairs, both for scalars and recursively for `Value::Array`.
    #[must_use]
    pub fn safe_implication_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        if matches!(self, Value::Null) || matches!(other, Value::Null) {
            return None;
        }
        if matches!(self, Value::Float32(f) if f.get().is_nan())
            || matches!(self, Value::Float64(f) if f.get().is_nan())
            || matches!(other, Value::Float32(f) if f.get().is_nan())
            || matches!(other, Value::Float64(f) if f.get().is_nan())
        {
            return None;
        }
        match (self, other) {
            (Value::Array(a), Value::Array(b)) => {
                if !a.same_sql_family(b)
                    || !a
                        .elem_type()
                        .to_data_type()
                        .is_safe_implication_cmp_pair(b.elem_type().to_data_type())
                {
                    return None;
                }
                let mut it1 = a.iter();
                let mut it2 = b.iter();
                loop {
                    match (it1.next(), it2.next()) {
                        (Some(x), Some(y)) => {
                            let ord = match (&x, &y) {
                                (Value::Null, Value::Null) => core::cmp::Ordering::Equal,
                                (Value::Null, _) => core::cmp::Ordering::Greater,
                                (_, Value::Null) => core::cmp::Ordering::Less,
                                _ => x.safe_implication_cmp(&y)?,
                            };
                            if ord != core::cmp::Ordering::Equal {
                                return Some(ord);
                            }
                        }
                        (None, Some(_)) => return Some(core::cmp::Ordering::Less),
                        (Some(_), None) => return Some(core::cmp::Ordering::Greater),
                        (None, None) => break,
                    }
                }
                let ndim_ord = a.ndims().cmp(&b.ndims());
                if ndim_ord != core::cmp::Ordering::Equal {
                    return Some(ndim_ord);
                }
                let dims_ord = a.dims().cmp(&b.dims());
                if dims_ord != core::cmp::Ordering::Equal {
                    return Some(dims_ord);
                }
                return Some(a.lbounds().cmp(&b.lbounds()));
            }
            (Value::Decimal(a), Value::Decimal(b)) => {
                let exact = a.cmp_mixed(*b);
                let as_f64 =
                    F64::new(canonical_dec_to_f64(*a)).cmp(&F64::new(canonical_dec_to_f64(*b)));
                return (exact == as_f64).then_some(exact);
            }
            (
                Value::Int16(_) | Value::Int32(_) | Value::Int64(_),
                Value::Decimal(_) | Value::Float32(_) | Value::Float64(_),
            )
            | (
                Value::Decimal(_),
                Value::Int16(_)
                | Value::Int32(_)
                | Value::Int64(_)
                | Value::Float32(_)
                | Value::Float64(_),
            )
            | (
                Value::Float32(_) | Value::Float64(_),
                Value::Int16(_) | Value::Int32(_) | Value::Int64(_) | Value::Decimal(_),
            )
            | (Value::Timestamptz(_), Value::Date(_) | Value::Timestamp(_))
            | (Value::Date(_) | Value::Timestamp(_), Value::Timestamptz(_)) => return None,
            _ => {}
        }
        self.sql_cmp_mixed(other).ok().flatten()
    }

    /// Type-checked SQL comparison in `tz` (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`): promotes `Date` and
    /// `Timestamp` values to `Timestamptz` using `tz` when compared with a `Timestamptz`.
    pub fn sql_cmp_mixed_in_tz(
        &self,
        other: &Self,
        tz: &super::TimeZone,
    ) -> Result<Option<core::cmp::Ordering>> {
        if *self == Value::Null || *other == Value::Null {
            return Ok(None);
        }
        if let (Value::Array(a), Value::Array(b)) = (self, other) {
            return a.cmp_mixed_in_tz(b, tz).map(Some);
        }
        if !tz.is_utc() {
            match (self, other) {
                (Value::Date(d), Value::Timestamptz(t)) => {
                    let dt = tz.local_to_utc(d.to_timestamp_micros())?;
                    return Ok(Some(dt.cmp(t)));
                }
                (Value::Timestamptz(t), Value::Date(d)) => {
                    let dt = tz.local_to_utc(d.to_timestamp_micros())?;
                    return Ok(Some(t.cmp(&dt)));
                }
                (Value::Timestamp(a), Value::Timestamptz(b)) => {
                    let ua = tz.local_to_utc(*a)?;
                    return Ok(Some(ua.cmp(b)));
                }
                (Value::Timestamptz(a), Value::Timestamp(b)) => {
                    let ub = tz.local_to_utc(*b)?;
                    return Ok(Some(a.cmp(&ub)));
                }
                _ => {}
            }
        }
        self.sql_cmp_mixed(other)
    }

    /// Type-checked SQL comparison (`NULL` propagates as `Ok(None)`, mixed numeric values compare
    /// accurately across `Int16`, `Int32`, `Int64`, `Float32`, `Float64`, and `Decimal`, and
    /// incompatible types return [`Error::InvalidQuery`]; docs/internals/sql-and-types.md).
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidQuery` when `self` and `other` are non-NULL values of incompatible
    /// [`TypeKind`]s.
    pub fn sql_cmp_mixed(&self, other: &Self) -> Result<Option<core::cmp::Ordering>> {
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
            return Ok(cmp_i64_f64(i, f).map(core::cmp::Ordering::reverse));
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
        if at.kind() != bt.kind() || at.enum_type_id() != bt.enum_type_id() {
            return Err(Error::InvalidQuery {
                kind: crate::QueryErrorKind::UndefinedFunction,
                message: format!("comparison of {at:?} with {bt:?}"),
            });
        }
        Ok(self.sql_cmp(other))
    }

    /// Total ordering for `ORDER BY` over non-NULL values, comparing mixed-scale `Decimal`s and
    /// cross-numeric values numerically while falling back to `Ord::cmp` for all other variants
    /// (`docs/internals/sql-and-types.md`).
    pub fn sql_order_cmp(&self, other: &Self) -> core::cmp::Ordering {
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
            return cmp_i64_f64(i, f).unwrap_or(core::cmp::Ordering::Equal);
        }
        if let (Some(f), Some(i)) = (self.as_f64(), other.as_i64()) {
            return cmp_i64_f64(i, f)
                .map(core::cmp::Ordering::reverse)
                .unwrap_or(core::cmp::Ordering::Equal);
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
    /// `docs/internals/sql-and-types.md`).
    ///
    /// Uses exact mathematical comparison across integer, decimal, and float types (and injective
    /// midnight promotion from `Date` to `Timestamp`) so equality is reflexive, symmetric,
    /// transitive, and consistent with [`Self::sql_set_hash`].
    pub fn sql_set_eq(&self, other: &Self) -> bool {
        if let (Value::Array(a), Value::Array(b)) = (self, other) {
            return a.sql_set_eq(b);
        }
        self.sql_set_eq_scalar(other)
    }

    /// Scalar-only [`Self::sql_set_eq`] (no `Value::Array` recursion) used by both
    /// [`Self::sql_set_eq`] and [`crate::ArrayVal::sql_set_eq`].
    pub(crate) fn sql_set_eq_scalar(&self, other: &Self) -> bool {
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
            return cmp_i64_f64(i, f) == Some(core::cmp::Ordering::Equal);
        }
        if let (Some(f), Some(i)) = (self.as_f64(), other.as_i64()) {
            return cmp_i64_f64(i, f) == Some(core::cmp::Ordering::Equal);
        }
        if let (Value::Decimal(d), Some(f)) = (self, other.as_f64()) {
            return !f.is_nan() && cmp_decimal_f64(*d, f) == core::cmp::Ordering::Equal;
        }
        if let (Some(f), Value::Decimal(d)) = (self.as_f64(), other) {
            return !f.is_nan() && cmp_decimal_f64(*d, f) == core::cmp::Ordering::Equal;
        }
        match (self, other) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Text(a), Value::Text(b)) => a == b,
            (Value::Json(a), Value::Json(b)) => a == b,
            (Value::Bytes(a), Value::Bytes(b)) => a == b,
            (Value::Uuid(a), Value::Uuid(b)) => a == b,
            (Value::Decimal(da), Value::Decimal(db)) => da.canonical_key() == db.canonical_key(),
            (Value::Date(d), Value::Timestamp(t) | Value::Timestamptz(t))
            | (Value::Timestamp(t) | Value::Timestamptz(t), Value::Date(d)) => {
                d.to_timestamp_micros() == *t
            }
            (Value::Date(a), Value::Date(b)) => a == b,
            (
                Value::Timestamp(a) | Value::Timestamptz(a),
                Value::Timestamp(b) | Value::Timestamptz(b),
            ) => a == b,
            (Value::Interval(a), Value::Interval(b)) => a == b,
            (Value::Time(a), Value::Time(b)) => a == b,
            (Value::Enum(a), Value::Enum(b)) => a == b,
            _ => false,
        }
    }

    /// Scale- and numeric-representation-invariant hash consistent with [`Self::sql_set_eq`] for
    /// `DISTINCT` / `GROUP BY` / `UNION` hash tables (`docs/internals/sql-and-types.md`).
    #[allow(clippy::cast_precision_loss)]
    pub fn sql_set_hash<H: core::hash::Hasher>(&self, state: &mut H) {
        if let Value::Array(a) = self {
            a.sql_set_hash(state);
            return;
        }
        self.sql_set_hash_scalar(state);
    }

    /// Scalar-only [`Self::sql_set_hash`] (no `Value::Array` recursion) used by both
    /// [`Self::sql_set_hash`] and [`crate::ArrayVal::sql_set_hash`].
    #[allow(clippy::cast_precision_loss)]
    pub(crate) fn sql_set_hash_scalar<H: core::hash::Hasher>(&self, state: &mut H) {
        use core::hash::Hash;
        match self {
            Value::Null => 0u8.hash(state),
            Value::Bool(b) => {
                1u8.hash(state);
                b.hash(state);
            }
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
            Value::Text(s) => {
                7u8.hash(state);
                s.hash(state);
            }
            Value::Json(j) => {
                8u8.hash(state);
                j.hash(state);
            }
            Value::Date(d) => {
                0xDF_u8.hash(state);
                d.to_timestamp_micros().hash(state);
            }
            Value::Timestamp(t) | Value::Timestamptz(t) => {
                0xDF_u8.hash(state);
                t.hash(state);
            }
            Value::Interval(iv) => {
                15u8.hash(state);
                iv.hash(state);
            }
            Value::Time(t) => {
                16u8.hash(state);
                t.hash(state);
            }
            Value::Bytes(b) => {
                13u8.hash(state);
                b.hash(state);
            }
            Value::Uuid(u) => {
                14u8.hash(state);
                u.hash(state);
            }
            Value::Enum(ev) => {
                17u8.hash(state);
                ev.hash(state);
            }
            Value::Array(_) => unreachable!("scalar sql_set_hash called on Array"),
        }
    }

    /// Converts a [`Value::Decimal`] to its canonical IEEE-754 `f64` representation for
    /// mixed `Decimal` vs `Float64` comparisons (`docs/internals/sql-and-types.md`); returns `None` for non-decimal
    /// values.
    pub fn decimal_to_f64(&self) -> Option<F64> {
        match self {
            Value::Decimal(d) => Some(F64::new(canonical_dec_to_f64(*d))),
            _ => None,
        }
    }
}
