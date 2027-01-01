//! Values and their comparison semantics (docs/internals/sql-and-types.md).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use alloc::sync::Arc;
use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};

use crate::error::Result;
use crate::ids::EnumTypeId;
use crate::types::{Date, Decimal, TimestampMicros, TypeKind};

/// A user-defined `ENUM` value carrying its [`EnumTypeId`] and immutable definition-order
/// `sort_order` (`docs/internals/sql-and-types.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EnumVal {
    /// Owning enum type identifier.
    pub type_id: EnumTypeId,
    /// Immutable gap-spaced definition-order sort key (`PhysicalType::I64`).
    pub sort_order: i64,
}

impl EnumVal {
    /// Creates an [`EnumVal`] for `type_id` and `sort_order`.
    #[inline]
    #[must_use]
    pub const fn new(type_id: EnumTypeId, sort_order: i64) -> Self {
        Self {
            type_id,
            sort_order,
        }
    }
}

/// The canonical NaN produced by [`F64::new`].
pub const CANONICAL_NAN_BITS: u64 = 0x7ff8_0000_0000_0000;

/// The canonical NaN produced by [`F32::new`].
pub const CANONICAL_NAN32_BITS: u32 = 0x7fc0_0000;

/// A canonicalized `f32` with a total order.
///
/// [`F32::new`] maps `-0.0` to `+0.0` and every NaN to one NaN with bits
/// [`CANONICAL_NAN32_BITS`]. Equality, ordering and hashing then follow [`f32::total_cmp`]: NaN
/// equals NaN and sorts after `+inf`.
#[derive(Clone, Copy)]
pub struct F32(f32);

impl F32 {
    /// Canonicalizes and wraps a 32-bit float.
    pub fn new(v: f32) -> Self {
        if v.is_nan() {
            Self(f32::from_bits(CANONICAL_NAN32_BITS))
        } else if v == 0.0 {
            Self(0.0)
        } else {
            Self(v)
        }
    }

    /// Returns the canonical float.
    pub fn get(self) -> f32 {
        self.0
    }
}

impl PartialEq for F32 {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for F32 {}

impl PartialOrd for F32 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for F32 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl Hash for F32 {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.to_bits().hash(state);
    }
}

impl fmt::Debug for F32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// A canonicalized `f64` with a total order.
///
/// [`F64::new`] maps `-0.0` to `+0.0` and every NaN to one NaN with bits
/// [`CANONICAL_NAN_BITS`]. Equality, ordering and hashing then follow [`f64::total_cmp`]: NaN
/// equals NaN and sorts after `+inf`.
#[derive(Clone, Copy)]
pub struct F64(f64);

impl F64 {
    /// Canonicalizes and wraps a float.
    pub fn new(v: f64) -> Self {
        if v.is_nan() {
            Self(f64::from_bits(CANONICAL_NAN_BITS))
        } else if v == 0.0 {
            Self(0.0)
        } else {
            Self(v)
        }
    }

    /// Returns the canonical float.
    pub fn get(self) -> f64 {
        self.0
    }
}

impl PartialEq for F64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for F64 {}

impl PartialOrd for F64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for F64 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl Hash for F64 {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.to_bits().hash(state);
    }
}

impl fmt::Debug for F64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// Validated JSON, stored as compact canonical text.
///
/// Normalization validates RFC 8259 syntax, sorts object keys by UTF-8 byte order, keeps the last
/// value on duplicate keys, canonicalizes string escapes, and preserves number lexemes verbatim.
/// Equality is equality of the normalized text (`1` and `1.0` differ).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Json(Arc<str>);

impl Json {
    /// Parses and normalizes JSON text using the pure-Rust RFC 8259 validator and tape normalizer.
    pub fn parse(text: &str) -> Result<Self> {
        Self::parse_tracked(text, crate::ctx::SharedResources::default())
    }

    /// [`Self::parse`] with intermediate [`crate::JsonTape`] allocations charged against `res`
    /// (`ADR-0113`).
    pub fn parse_tracked(text: &str, res: crate::ctx::SharedResources) -> Result<Self> {
        if crate::json::is_already_canonical_json(text)? {
            return Ok(Self(Arc::from(text)));
        }
        let canonical = crate::json::normalize_json_tracked(text, res)?;
        Ok(Self(Arc::from(canonical)))
    }

    /// Builds a canonical flat JSON object directly from `(key, scalar)` pairs without allocating
    /// any intermediate map or owned `String` keys/values.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidJson` if any `Float64` field is `NaN` or infinite.
    pub fn from_flat_object(fields: &[(&str, crate::JsonScalarRef<'_>)]) -> Result<Self> {
        crate::json::json_from_flat_object(fields)
    }

    /// Wraps already-canonical normalized JSON text produced by internal encoders (docs/internals/indexes-and-segments.md).
    pub(crate) fn from_canonical_string(text: String) -> Self {
        Self(Arc::from(text))
    }

    /// Wraps already-canonical normalized JSON text produced by internal encoders, enforcing
    /// [`crate::json::MAX_JSON_NESTING_DEPTH`] before constructing `Json`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::Error::InvalidJson`] if container nesting exceeds
    /// [`crate::json::MAX_JSON_NESTING_DEPTH`].
    pub(crate) fn try_from_canonical_string(text: String) -> Result<Self> {
        crate::json::check_json_depth(&text, crate::json::MAX_JSON_NESTING_DEPTH)?;
        Ok(Self(Arc::from(text)))
    }

    /// Wraps an already-canonical normalized JSON slice produced by internal encoders.
    pub(crate) fn from_canonical_str(text: &str) -> Self {
        Self(Arc::from(text))
    }

    /// Returns the normalized text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Json {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Json({})", self.0)
    }
}

/// A single value.
///
/// `Eq`, `Ord` and `Hash` form a **total, internal** order used for keys, grouping and
/// deterministic iteration: `Null` sorts first, values of different types order by variant
/// (`Null < Bool < Int16 < Int32 < Int64 < Float32 < Float64 < Text < Json < Decimal < Date <
/// Timestamp < Bytes < Uuid`), and `Text`/`Json`/`Uuid` compare by bytes. Within one type the
/// order is numeric (decimals of one scale by their units, docs/internals/sql-and-types.md). Queries never
/// observe the cross-type order, because there are no implicit casts. SQL comparison semantics are
/// [`Value::sql_eq`] and [`Value::sql_cmp`]. Everything else type-specific is in [`crate::types`]
/// (docs/internals/sql-and-types.md).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Value {
    /// SQL NULL.
    Null,
    /// Boolean.
    Bool(bool),
    /// 16-bit signed integer (`SMALLINT` / `INT2`).
    Int16(i16),
    /// 32-bit signed integer (`INT` / `INTEGER` / `INT4`).
    Int32(i32),
    /// 64-bit signed integer (`BIGINT` / `INT8`).
    Int64(i64),
    /// Canonicalized 32-bit float (`REAL` / `FLOAT4`).
    Float32(F32),
    /// Canonicalized 64-bit float (`DOUBLE PRECISION` / `FLOAT8`).
    Float64(F64),
    /// UTF-8 text.
    Text(Arc<str>),
    /// Normalized JSON.
    Json(Json),
    /// An exact decimal (docs/internals/sql-and-types.md).
    Decimal(Decimal),
    /// A date (docs/internals/sql-and-types.md).
    Date(Date),
    /// A timestamp without time zone in microseconds (docs/internals/sql-and-types.md).
    Timestamp(TimestampMicros),
    /// A UTC timestamp with time zone in microseconds (`docs/internals/sql-and-types.md`).
    Timestamptz(TimestampMicros),
    /// A 16-byte calendar + time interval (`docs/internals/sql-and-types.md`).
    Interval(crate::types::Interval),
    /// A time of day without time zone (`docs/internals/sql-and-types.md`).
    Time(crate::types::TimeMicros),
    /// Raw binary bytes (`BLOB` / `BYTEA`).
    Bytes(Arc<[u8]>),
    /// 128-bit RFC 4122 UUID (`UUID`).
    Uuid([u8; 16]),
    /// User-defined `ENUM` value (`docs/internals/sql-and-types.md`).
    Enum(EnumVal),
    /// Compact binary PostgreSQL array (`docs/internals/sql-and-types.md`).
    Array(crate::array_val::ArrayVal),
}

const _: () = assert!(core::mem::size_of::<Value>() == 24);

impl Value {
    /// Creates a 32-bit float value, canonicalizing it.
    pub fn float32(v: f32) -> Self {
        Self::Float32(F32::new(v))
    }

    /// Creates a 64-bit float value, canonicalizing it.
    pub fn float(v: f64) -> Self {
        Self::Float64(F64::new(v))
    }

    /// Creates a text value.
    pub fn text(s: &str) -> Self {
        Self::Text(Arc::from(s))
    }

    /// Creates a raw binary bytes value.
    pub fn bytes(b: impl Into<Arc<[u8]>>) -> Self {
        Self::Bytes(b.into())
    }

    /// Creates a 128-bit UUID value.
    pub const fn uuid(bytes: [u8; 16]) -> Self {
        Self::Uuid(bytes)
    }

    /// Creates a user-defined `ENUM` value (`docs/internals/sql-and-types.md`).
    pub const fn enum_val(type_id: EnumTypeId, sort_order: i64) -> Self {
        Self::Enum(EnumVal::new(type_id, sort_order))
    }

    /// Creates a binary array value (`docs/internals/sql-and-types.md`).
    pub const fn array(arr: crate::array_val::ArrayVal) -> Self {
        Self::Array(arr)
    }

    /// Creates an [`crate::types::Interval`] value (`docs/internals/sql-and-types.md`).
    pub const fn interval(months: i32, days: i32, micros: i64) -> Self {
        Self::Interval(crate::types::Interval::new(months, days, micros))
    }

    /// Creates a [`crate::types::TimeMicros`] value from microseconds since midnight (`docs/internals/sql-and-types.md`).
    pub fn time_micros(micros: i64) -> Result<Self> {
        crate::types::TimeMicros::from_micros(micros).map(Self::Time)
    }

    /// Estimated heap bytes owned by this value beyond `size_of::<Value>()` (`ADR-0113`).
    ///
    /// Kept exhaustive inside `value.rs` (`docs/internals/sql-and-types.md`) so adding a new `Value` variant forces its
    /// heap footprint to be classified at compile time.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        let oh = crate::query_memory::VALUE_OVERHEAD;
        match self {
            Self::Text(s) => s.len().saturating_add(oh),
            Self::Json(j) => j.as_str().len().saturating_add(oh),
            Self::Bytes(b) => b.len().saturating_add(oh),
            Self::Array(a) => a.byte_len().saturating_add(oh),
            Self::Null
            | Self::Bool(_)
            | Self::Int16(_)
            | Self::Int32(_)
            | Self::Int64(_)
            | Self::Float32(_)
            | Self::Float64(_)
            | Self::Decimal(_)
            | Self::Date(_)
            | Self::Timestamp(_)
            | Self::Timestamptz(_)
            | Self::Interval(_)
            | Self::Time(_)
            | Self::Uuid(_)
            | Self::Enum(_) => 0,
        }
    }

    /// Approximate logical payload bytes for schema-evolved default size bounding.
    #[must_use]
    pub fn evolved_default_bytes(&self) -> usize {
        match self {
            Self::Null => 0,
            Self::Bool(_) => 1,
            Self::Int16(_) => 2,
            Self::Int32(_) | Self::Float32(_) | Self::Date(_) => 4,
            Self::Int64(_)
            | Self::Float64(_)
            | Self::Timestamp(_)
            | Self::Timestamptz(_)
            | Self::Time(_) => 8,
            Self::Enum(_) => 12,
            Self::Decimal(_) | Self::Uuid(_) | Self::Interval(_) => 16,
            Self::Text(s) => s.len(),
            Self::Json(j) => j.as_str().len(),
            Self::Bytes(b) => b.len(),
            Self::Array(a) => a.byte_len(),
        }
    }

    /// Widens any integer value (`Int16`, `Int32`, `Int64`) to `i64`.
    #[inline]
    pub const fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::Int16(n) => Some(n as i64),
            Self::Int32(n) => Some(n as i64),
            Self::Int64(n) => Some(n),
            _ => None,
        }
    }

    /// Returns the exact integer value as `i128` for integer values and scale-0 `Decimal` values
    /// (`docs/internals/sql-and-types.md`).
    #[inline]
    pub fn as_exact_i128(&self) -> Option<i128> {
        match *self {
            Self::Int16(n) => Some(n as i128),
            Self::Int32(n) => Some(n as i128),
            Self::Int64(n) => Some(n as i128),
            Self::Decimal(d) if d.scale() == 0 => Some(d.units()),
            _ => None,
        }
    }

    /// Widens any float value (`Float32`, `Float64`) to `f64`.
    #[inline]
    pub fn as_f64(&self) -> Option<f64> {
        match *self {
            Self::Float32(f) => Some(f64::from(f.get())),
            Self::Float64(f) => Some(f.get()),
            _ => None,
        }
    }

    /// The kind of a non-NULL value (`None` for NULL). A value has no full
    /// [`crate::DataType`]: a decimal's precision belongs to its column (docs/internals/sql-and-types.md).
    pub fn kind(&self) -> Option<TypeKind> {
        Some(match self {
            Self::Null => return None,
            Self::Bool(_) => TypeKind::Bool,
            Self::Int16(_) => TypeKind::Int16,
            Self::Int32(_) => TypeKind::Int32,
            Self::Int64(_) => TypeKind::Int64,
            Self::Float32(_) => TypeKind::Float32,
            Self::Float64(_) => TypeKind::Float64,
            Self::Text(_) => TypeKind::Text,
            Self::Json(_) => TypeKind::Json,
            Self::Decimal(_) => TypeKind::Decimal,
            Self::Date(_) => TypeKind::Date,
            Self::Timestamp(_) => TypeKind::Timestamp,
            Self::Timestamptz(_) => TypeKind::Timestamptz,
            Self::Interval(_) => TypeKind::Interval,
            Self::Time(_) => TypeKind::Time,
            Self::Bytes(_) => TypeKind::Bytes,
            Self::Uuid(_) => TypeKind::Uuid,
            Self::Enum(_) => TypeKind::Enum,
            Self::Array(_) => TypeKind::Array,
        })
    }

    /// Whether two non-NULL values have the same logical type: the same kind and, for
    /// decimals, the same scale (for enums, the same `EnumTypeId`; for arrays, the same element
    /// tag and enum type ID).
    pub fn same_type(&self, other: &Value) -> bool {
        match (self, other) {
            (Self::Decimal(a), Self::Decimal(b)) => a.scale() == b.scale(),
            (Self::Enum(a), Self::Enum(b)) => a.type_id == b.type_id,
            (Self::Array(a), Self::Array(b)) => {
                a.elem_tag() == b.elem_tag() && a.enum_type_id() == b.enum_type_id()
            }
            _ => self.kind().is_some() && self.kind() == other.kind(),
        }
    }

    /// Whether `self` and `other` have identical ordered-index representation: uses
    /// [`crate::types::Interval::exact_eq`] for `Interval` (distinguishing `'1 mon'` from
    /// `'30 days'` and `'720:00:00'`) and element-wise checks on `Array` (`dims`, `lbounds`, and
    /// elements; `docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn identical_index_repr(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Interval(a), Self::Interval(b)) => a.exact_eq(*b),
            (Self::Array(a), Self::Array(b)) => {
                a.elem_tag() == b.elem_tag()
                    && a.enum_type_id() == b.enum_type_id()
                    && a.dims() == b.dims()
                    && a.lbounds() == b.lbounds()
                    && a.iter().zip(b.iter()).all(|(x, y)| match (&x, &y) {
                        (Self::Decimal(da), Self::Decimal(db)) => {
                            da.cmp_mixed(*db) == Ordering::Equal
                        }
                        _ => x.identical_index_repr(&y),
                    })
            }
            _ => self == other,
        }
    }

    /// SQL equality with three-valued logic: `None` if either side is NULL.
    ///
    /// # Panics
    ///
    /// Panics if both sides are non-NULL and of different types. The query builder rejects
    /// such comparisons before execution (docs/internals/sql-and-types.md).
    pub fn sql_eq(&self, other: &Self) -> Option<bool> {
        self.sql_cmp(other).map(Ordering::is_eq)
    }

    /// SQL comparison with three-valued logic: `None` if either side is NULL.
    ///
    /// # Panics
    ///
    /// Panics if both sides are non-NULL and of different types.
    pub fn sql_cmp(&self, other: &Self) -> Option<Ordering> {
        if matches!(self, Self::Null) || matches!(other, Self::Null) {
            return None;
        }
        if let (Self::Decimal(a), Self::Decimal(b)) = (self, other) {
            return Some(a.cmp_mixed(*b));
        }
        if let (Some(a), Some(b)) = (self.as_i64(), other.as_i64()) {
            return Some(a.cmp(&b));
        }
        if let (Some(a), Some(b)) = (self.as_f64(), other.as_f64()) {
            return Some(F64::new(a).cmp(&F64::new(b)));
        }
        if let (
            Self::Timestamp(a) | Self::Timestamptz(a),
            Self::Timestamp(b) | Self::Timestamptz(b),
        ) = (self, other)
        {
            return Some(a.cmp(b));
        }
        if let (Self::Array(a), Self::Array(b)) = (self, other)
            && a.same_sql_family(b)
        {
            return a.cmp_mixed(b).ok();
        }
        assert!(
            self.same_type(other),
            "SQL comparison of different types: {self:?}, {other:?}"
        );
        Some(self.cmp(other))
    }

    /// Formats a non-NULL, non-Bytes value as its canonical SQL text representation in `tz`
    /// (`CAST(v AS TEXT)`; `docs/internals/sql-and-types.md`). Returns `None` for `Null` and `Bytes`.
    pub fn format_text_in_tz(&self, tz: &crate::TimeZone) -> Option<String> {
        Some(match self {
            Self::Null | Self::Bytes(_) => return None,
            Self::Int16(n) => n.to_string(),
            Self::Int32(n) => n.to_string(),
            Self::Int64(n) => n.to_string(),
            Self::Float32(f) => crate::types::format_pg_f32(f.get()),
            Self::Float64(f) => crate::types::format_pg_f64(f.get()),
            Self::Bool(b) => (if *b { "true" } else { "false" }).to_owned(),
            Self::Text(s) => s.to_string(),
            Self::Json(j) => j.as_str().to_owned(),
            Self::Decimal(d) => d.to_string(),
            Self::Date(d) => d.to_string(),
            Self::Timestamp(t) => t.format_pg(),
            Self::Timestamptz(t) => t.format_pg_tz_in(tz),
            Self::Interval(iv) => iv.format_pg(),
            Self::Time(t) => t.format_pg(),
            Self::Uuid(b) => crate::types::format_uuid_bytes(b),
            Self::Enum(ev) => format!("enum({}:{})", ev.type_id.get(), ev.sort_order),
            Self::Array(a) => a.format_pg_text_in_tz(tz),
        })
    }

    /// Formats a non-NULL, non-Bytes value as its canonical SQL text representation in `tz`,
    /// resolving [`Value::Enum`] and enum-array labels via `enums` (`docs/internals/sql-and-types.md`).
    ///
    /// Fails closed with [`crate::Error::InvalidValue`] if an enum type or label is missing from `enums`
    /// rather than fabricating an internal `"enum(id:ord)"` string.
    pub fn try_format_text_with_enums(
        &self,
        tz: &crate::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Result<Option<String>> {
        match self {
            Self::Enum(ev) => enums(ev.type_id)
                .and_then(|def| def.label_of(ev.sort_order).map(str::to_owned))
                .map(Some)
                .ok_or_else(|| missing_enum_error(*ev)),
            Self::Array(a) => a.try_format_pg_text_with_enums(tz, enums).map(Some),
            _ => Ok(self.format_text_in_tz(tz)),
        }
    }

    /// Formats a non-NULL, non-Bytes value as its canonical SQL text representation (`CAST(v AS TEXT)`).
    /// Returns `None` for `Null` and `Bytes`.
    pub fn format_text(&self) -> Option<String> {
        self.format_text_in_tz(&crate::TimeZone::UTC)
    }
}

/// Fail-closed error returned when SQL, JSON, or wire formatting encounters a [`Value::Enum`]
/// whose [`crate::EnumDef`] or label is absent from the active catalog lookup.
pub(crate) fn missing_enum_error(ev: crate::EnumVal) -> crate::Error {
    crate::Error::InvalidValue {
        message: format!(
            "enum type #{} label (sort_order={}) is missing from catalog lookup",
            ev.type_id.get(),
            ev.sort_order
        ),
    }
}

impl Value {
    /// Appends the PostgreSQL `to_jsonb` / `to_json` encoding of any non-recursive scalar `Value`
    /// to `out`, returning `true` when handled (`false` for `Json`, `Array`, and `Enum` which
    /// requires catalog label lookup).
    ///
    /// Lives in `value.rs` so `Decimal`/`Date`/`Timestamp` stay at the single type-dispatch point
    /// (`docs/internals/sql-and-types.md`).
    pub(crate) fn write_json_scalar_in_tz(
        &self,
        tz: &crate::TimeZone,
        out: &mut String,
        write_str: fn(&mut String, &str),
    ) -> bool {
        use alloc::fmt::Write as _;
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Int16(n) => {
                let _ = write!(out, "{n}");
            }
            Self::Int32(n) => {
                let _ = write!(out, "{n}");
            }
            Self::Int64(n) => {
                let _ = write!(out, "{n}");
            }
            Self::Float32(f) => {
                let x = f.get();
                if x.is_finite() {
                    out.push_str(&crate::types::format_pg_f32(x));
                } else if x.is_nan() {
                    out.push_str("\"NaN\"");
                } else if x > 0.0 {
                    out.push_str("\"Infinity\"");
                } else {
                    out.push_str("\"-Infinity\"");
                }
            }
            Self::Float64(f) => {
                let x = f.get();
                if x.is_finite() {
                    out.push_str(&crate::types::format_pg_f64(x));
                } else if x.is_nan() {
                    out.push_str("\"NaN\"");
                } else if x > 0.0 {
                    out.push_str("\"Infinity\"");
                } else {
                    out.push_str("\"-Infinity\"");
                }
            }
            Self::Decimal(d) => {
                let _ = write!(out, "{d}");
            }
            Self::Text(s) => write_str(out, s),
            Self::Bytes(b) => {
                out.push_str("\"\\\\x");
                for &byte in b.iter() {
                    let _ = write!(out, "{byte:02x}");
                }
                out.push('"');
            }
            Self::Date(d) => {
                let s = d.to_string();
                write_str(out, &s);
            }
            Self::Time(t) => write_str(out, &t.format_pg()),
            Self::Timestamp(ts) => {
                let iso = ts.format_pg().replacen(' ', "T", 1);
                write_str(out, &iso);
            }
            Self::Timestamptz(ts) => {
                let mut iso = ts.format_pg_tz_in(tz).replacen(' ', "T", 1);
                // PostgreSQL `to_jsonb(timestamptz)` uses ISO 8601 `±HH:MM` offsets.
                let bytes = iso.as_bytes();
                if bytes.len() >= 3
                    && matches!(bytes[bytes.len() - 3], b'+' | b'-')
                    && bytes[bytes.len() - 2].is_ascii_digit()
                    && bytes[bytes.len() - 1].is_ascii_digit()
                {
                    iso.push_str(":00");
                }
                write_str(out, &iso);
            }
            Self::Interval(iv) => write_str(out, &iv.format_pg()),
            Self::Uuid(u) => write_str(out, &crate::types::format_uuid_bytes(u)),
            Self::Enum(_) | Self::Json(_) | Self::Array(_) => return false,
        }
        true
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Self::Int64(v)
    }
}

impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Self::float(v)
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Self::text(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use proptest::prelude::*;
    use std::collections::hash_map::DefaultHasher;

    fn hash_of<T: Hash>(v: &T) -> u64 {
        let mut h = DefaultHasher::new();
        v.hash(&mut h);
        h.finish()
    }

    #[test]
    fn float_canonicalization() {
        assert_eq!(F64::new(-0.0).get().to_bits(), 0.0f64.to_bits());
        assert_eq!(F64::new(f64::NAN).get().to_bits(), CANONICAL_NAN_BITS);
        assert_eq!(F64::new(-f64::NAN).get().to_bits(), CANONICAL_NAN_BITS);
        assert_eq!(F64::new(f64::NAN), F64::new(-f64::NAN));
        assert_eq!(F64::new(-0.0), F64::new(0.0));
        assert!(F64::new(f64::NAN) > F64::new(f64::INFINITY));
        assert!(F64::new(f64::NEG_INFINITY) < F64::new(-1.0));
    }

    #[test]
    fn json_keys_are_sorted_and_compact() {
        let j = Json::parse(r#"{ "b": 1, "a": [true, null] }"#).unwrap();
        assert_eq!(j.as_str(), r#"{"a":[true,null],"b":1}"#);
        assert_eq!(
            Json::parse(r#"{"a":1,"a":2}"#).unwrap().as_str(),
            r#"{"a":2}"#
        );
        assert_ne!(Json::parse("1").unwrap(), Json::parse("1.0").unwrap());
        assert!(matches!(Json::parse("{"), Err(Error::InvalidJson { .. })));
    }

    #[test]
    fn type_rank_order() {
        let ordered = [
            Value::Null,
            Value::Bool(true),
            Value::Int64(-5),
            Value::float(-1.0),
            Value::text("a"),
            Value::Json(Json::parse("0").unwrap()),
        ];
        assert!(ordered.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn sql_null_semantics() {
        assert_eq!(Value::Null.sql_eq(&Value::Null), None);
        assert_eq!(Value::Int64(1).sql_eq(&Value::Null), None);
        assert_eq!(Value::Int64(1).sql_eq(&Value::Int64(1)), Some(true));
        assert_eq!(
            Value::text("é").sql_cmp(&Value::text("z")),
            Some(Ordering::Greater)
        );
    }

    #[test]
    #[should_panic(expected = "different types")]
    fn sql_mixed_types_panic() {
        let _ = Value::Int64(1).sql_eq(&Value::Bool(true));
    }

    fn any_f64() -> impl Strategy<Value = f64> {
        prop_oneof![
            any::<f64>(),
            Just(f64::NAN),
            Just(-f64::NAN),
            Just(0.0),
            Just(-0.0),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
            (any::<u64>()).prop_map(f64::from_bits),
        ]
    }

    fn json_value() -> impl Strategy<Value = Value> {
        prop_oneof![
            any::<i64>().prop_map(|n| n.to_string()),
            "[a-c]{0,3}".prop_map(|s| format!(r#"{{"{s}":[1,"{s}"]}}"#)),
            Just("null".to_owned()),
            Just("[true,false]".to_owned()),
        ]
        .prop_map(|text| Value::Json(Json::parse(&text).unwrap()))
    }

    /// A pair of values of one type (or NULL on either side).
    fn same_type_pair() -> impl Strategy<Value = (Value, Value)> {
        let nullable =
            |s: BoxedStrategy<Value>| prop_oneof![1 => Just(Value::Null), 6 => s].boxed();
        prop_oneof![
            (
                nullable(any::<i64>().prop_map(Value::Int64).boxed()),
                nullable(any::<i64>().prop_map(Value::Int64).boxed())
            ),
            (
                nullable(any_f64().prop_map(Value::float).boxed()),
                nullable(any_f64().prop_map(Value::float).boxed())
            ),
            (
                nullable(any::<bool>().prop_map(Value::Bool).boxed()),
                nullable(any::<bool>().prop_map(Value::Bool).boxed())
            ),
            (
                nullable(".{0,4}".prop_map(|s| Value::text(&s)).boxed()),
                nullable(".{0,4}".prop_map(|s| Value::text(&s)).boxed())
            ),
            (
                nullable(json_value().boxed()),
                nullable(json_value().boxed())
            ),
        ]
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        #[test]
        fn f64_order_consistent_with_eq_and_hash(a in any_f64(), b in any_f64()) {
            let (x, y) = (F64::new(a), F64::new(b));
            prop_assert_eq!(x == y, x.cmp(&y) == Ordering::Equal);
            prop_assert_eq!(x.cmp(&y), y.cmp(&x).reverse());
            if x == y {
                prop_assert_eq!(hash_of(&x), hash_of(&y));
            }
            prop_assert_eq!(F64::new(x.get()), x);
            let bits = x.get().to_bits();
            prop_assert!(!x.get().is_nan() || bits == CANONICAL_NAN_BITS);
            prop_assert!(bits != (-0.0f64).to_bits());
        }

        #[test]
        fn value_sql_semantics((a, b) in same_type_pair()) {
            let has_null = a == Value::Null || b == Value::Null;
            prop_assert_eq!(a.sql_eq(&b).is_none(), has_null);
            if !has_null {
                prop_assert_eq!(a.sql_cmp(&b), Some(a.cmp(&b)));
                prop_assert_eq!(a.sql_eq(&b), Some(a == b));
            }
            if a == b {
                prop_assert_eq!(hash_of(&a), hash_of(&b));
            }
        }
    }

    fn json_tree() -> impl Strategy<Value = serde_json::Value> {
        let leaf = prop_oneof![
            Just(serde_json::Value::Null),
            any::<bool>().prop_map(serde_json::Value::Bool),
            any::<i64>().prop_map(|n| serde_json::json!(n)),
            (-1e6f64..1e6).prop_map(|f| serde_json::json!(f)),
            "[a-zé\"\\\\ ]{0,5}".prop_map(serde_json::Value::String),
        ];
        leaf.prop_recursive(3, 24, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(serde_json::Value::Array),
                prop::collection::btree_map("[a-c]{1,2}", inner, 0..4)
                    .prop_map(|m| serde_json::Value::Object(m.into_iter().collect())),
            ]
        })
    }

    /// Serializes with object keys in a seed-dependent order and arbitrary whitespace.
    fn render(v: &serde_json::Value, seed: u64, out: &mut String) {
        let ws = |out: &mut String, n: u64| out.push_str([" ", "", "\n ", "\t"][(n % 4) as usize]);
        match v {
            serde_json::Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    ws(out, seed.wrapping_add(i as u64));
                    render(item, seed.rotate_left(7) ^ i as u64, out);
                }
                out.push(']');
            }
            serde_json::Value::Object(map) => {
                let mut entries: Vec<_> = map.iter().collect();
                if seed % 2 == 1 {
                    entries.reverse();
                }
                let shift = (seed as usize) % entries.len().max(1);
                entries.rotate_left(shift);
                out.push('{');
                for (i, (k, item)) in entries.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    ws(out, seed.wrapping_add(i as u64));
                    out.push_str(&serde_json::Value::String(k.clone()).to_string());
                    out.push(':');
                    render(item, seed.rotate_left(13) ^ i as u64, out);
                }
                out.push('}');
            }
            leaf => out.push_str(&leaf.to_string()),
        }
    }

    proptest! {
        #![proptest_config(rizzdb_seed::proptest_config())]

        #[test]
        fn json_normalization_ignores_key_order_and_whitespace(
            tree in json_tree(), s1 in any::<u64>(), s2 in any::<u64>()
        ) {
            let (mut a, mut b) = (String::new(), String::new());
            render(&tree, s1, &mut a);
            render(&tree, s2, &mut b);
            let ja = Json::parse(&a).unwrap();
            prop_assert_eq!(&ja, &Json::parse(&b).unwrap());
            prop_assert_eq!(Json::parse(ja.as_str()).unwrap(), ja);
        }
    }
}
