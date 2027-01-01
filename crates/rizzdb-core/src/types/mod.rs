//! Data types and everything type-specific (docs/internals/sql-and-types.md: the one type-dispatch point).
//!
//! `DataType`, its physical mapping, the checks of values against a type, the type predicates,
//! the aggregate result types and finishers, and parsing and display of `Decimal`, `Date`, and
//! `Timestamp`. Every other module dispatches on [`PhysicalType`] (or [`Physical`]) or calls
//! these functions; outside `types/` and `value.rs` (the `Value` definition) no non-test code
//! names a `Decimal`, `Date` or `Timestamp` variant (docs/internals/sql-and-types.md
//! `cargo xtask check-disallowed`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

pub(crate) mod array_key;
mod avg;
mod coercion;
mod datatype;
mod decimal;
mod interval_time;
mod pg_wire;
mod sample;
mod temporal;
#[cfg(kani)]
pub(crate) use temporal::{civil_from_days, days_from_civil, days_in_month, is_leap};
#[cfg(test)]
mod tests;
mod timezone;
mod value_wire;

use core::fmt;

use crate::error::{Error, Result};
use crate::value::{F32, F64, Json, Value};

pub use avg::AvgAcc;
#[cfg(kani)]
pub(crate) use avg::cmp_i64_f64;
pub use interval_time::{Interval, IntervalFields, TimeMicros, make_date};
pub(crate) use pg_wire::cast_json_to_decimal;
pub use pg_wire::{CastDescriptor, ScalarCastPath, lookup_scalar_cast};
pub use temporal::{
    canonicalize_uuid, format_pg_f32, format_pg_f64, format_uuid_bytes, i128_to_uuid,
    parse_uuid_bytes, uuid_to_i128,
};
pub use timezone::{MAX_PG_TZ_OFFSET_SECS, TimeZone};

/// The largest precision of a narrow [`DataType::Decimal`] stored physically as `i64` (18 digits;
/// `docs/internals/sql-and-types.md`).
pub const MAX_NARROW_DECIMAL_PRECISION: u8 = 18;

/// The largest precision of a [`DataType::Decimal`] (an `i128` holds 38 decimal digits;
/// `docs/internals/sql-and-types.md`).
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

/// Base PostgreSQL wire protocol OID reserved for user-defined `ENUM` types (`docs/internals/sql-and-types.md`).
///
/// Scalar enum `id` maps to `ENUM_OID_BASE + id * 2`; its array type maps to
/// `ENUM_OID_BASE + id * 2 + 1`.
pub const ENUM_OID_BASE: i32 = 200_000;

/// Column data types (docs/internals/sql-and-types.md; docs/internals/sql-and-types.md adds `Decimal`, `Date`, `Timestamp`, `Int16`, `Int32`,
/// and `Float32`; docs/internals/sql-and-types.md adds `Enum`).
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
    /// Calendar + time duration (`INTERVAL`, OID 1186; `docs/internals/sql-and-types.md`).
    Interval,
    /// Time of day without time zone, `00:00:00`..=`24:00:00` (`TIME`, OID 1083; `docs/internals/sql-and-types.md`).
    Time,
    /// User-defined `ENUM` type (`CREATE TYPE ... AS ENUM (...)`; `docs/internals/sql-and-types.md`).
    Enum(crate::ids::EnumTypeId),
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
    /// `interval[]`
    Interval,
    /// `time[]`
    Time,
    /// User-defined `enum[]` (`docs/internals/sql-and-types.md`).
    Enum(crate::ids::EnumTypeId),
}

impl ArrayElemType {
    /// Binary `ArrayVal` element tag for `Bool` (`docs/internals/sql-and-types.md`).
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
    /// Binary `ArrayVal` element tag for `Interval` (`docs/internals/sql-and-types.md`).
    pub const TAG_INTERVAL: u8 = 15;
    /// Binary `ArrayVal` element tag for `Time` (`docs/internals/sql-and-types.md`).
    pub const TAG_TIME: u8 = 16;
    /// Binary `ArrayVal` element tag for user-defined `Enum` (`docs/internals/sql-and-types.md`).
    pub const TAG_ENUM: u8 = 17;

    /// Returns the compact 1-byte element tag stored in [`crate::ArrayVal`] headers (`docs/internals/sql-and-types.md`).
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
            Self::Interval => Self::TAG_INTERVAL,
            Self::Time => Self::TAG_TIME,
            Self::Enum(_) => Self::TAG_ENUM,
        }
    }

    /// Decodes a 1-byte element tag from [`crate::ArrayVal`] headers (`docs/internals/sql-and-types.md`).
    ///
    /// For `TAG_ENUM`, returns `None`; callers must use [`Self::from_tag_with_enum`] with the
    /// 4-byte `EnumTypeId` stored in the extended header (`docs/internals/sql-and-types.md`).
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
            Self::TAG_INTERVAL => Self::Interval,
            Self::TAG_TIME => Self::Time,
            _ => return None,
        })
    }

    /// Decodes an element tag, resolving `TAG_ENUM` using `enum_id` (`docs/internals/sql-and-types.md`).
    #[inline]
    #[must_use]
    pub const fn from_tag_with_enum(
        tag: u8,
        enum_id: Option<crate::ids::EnumTypeId>,
    ) -> Option<Self> {
        if tag == Self::TAG_ENUM {
            match enum_id {
                Some(id) => Some(Self::Enum(id)),
                None => None,
            }
        } else {
            Self::from_tag(tag)
        }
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
            DataType::Interval => Some(Self::Interval),
            DataType::Time => Some(Self::Time),
            DataType::Enum(id) => Some(Self::Enum(id)),
            DataType::Array(_) => None,
        }
    }

    /// Number of distinct [`ArrayElemType`] enum variants.
    pub const VARIANT_COUNT: usize = 17;

    /// Exhaustive `0..VARIANT_COUNT` variant ordinal (zero `_ =>` wildcards so adding a new
    /// [`ArrayElemType`] variant fails compilation until [`Self::SAMPLE_VARIANTS`] is updated).
    #[inline]
    #[must_use]
    pub const fn variant_ordinal(self) -> usize {
        match self {
            Self::Int16 => 0,
            Self::Int32 => 1,
            Self::Int64 => 2,
            Self::Float32 => 3,
            Self::Float64 => 4,
            Self::Bool => 5,
            Self::Text => 6,
            Self::Json => 7,
            Self::Decimal { .. } => 8,
            Self::Date => 9,
            Self::Timestamp => 10,
            Self::Bytes => 11,
            Self::Uuid => 12,
            Self::Timestamptz => 13,
            Self::Interval => 14,
            Self::Time => 15,
            Self::Enum(_) => 16,
        }
    }

    /// One representative sample of every [`ArrayElemType`] variant (compile-time verified
    /// exhaustive against [`Self::variant_ordinal`]).
    pub const SAMPLE_VARIANTS: [Self; Self::VARIANT_COUNT] = [
        Self::Int16,
        Self::Int32,
        Self::Int64,
        Self::Float32,
        Self::Float64,
        Self::Bool,
        Self::Text,
        Self::Json,
        Self::Decimal {
            precision: 18,
            scale: 4,
        },
        Self::Date,
        Self::Timestamp,
        Self::Bytes,
        Self::Uuid,
        Self::Timestamptz,
        Self::Interval,
        Self::Time,
        Self::Enum(crate::ids::EnumTypeId::new(1)),
    ];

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
            Self::Interval => DataType::Interval,
            Self::Time => DataType::Time,
            Self::Enum(id) => DataType::Enum(id),
        }
    }
}

const _: () = {
    let mut seen = 0u32;
    let mut i = 0;
    while i < ArrayElemType::SAMPLE_VARIANTS.len() {
        let ord = ArrayElemType::SAMPLE_VARIANTS[i].variant_ordinal();
        assert!(ord < ArrayElemType::VARIANT_COUNT);
        let bit = 1u32 << ord;
        assert!(seen & bit == 0);
        seen |= bit;
        i += 1;
    }
    assert!(seen == (1u32 << ArrayElemType::VARIANT_COUNT) - 1);
};

/// The physical type of a data type (docs/internals/sql-and-types.md): what storage, kernels and the key
/// encoding dispatch on. Physical order equals logical order for every data type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PhysicalType {
    /// `i16`: `Int16`.
    I16,
    /// `i32`: `Int32`.
    I32,
    /// `i64`: `Int64`, narrow `Decimal` (`p ≤ 18` units), `Date` (days), `Timestamp`/`Timestamptz`/`Time` (microseconds), `Enum` (`sort_order`; `docs/internals/sql-and-types.md`).
    I64,
    /// `i128`: wide `Decimal` (`19 ≤ p ≤ 38` units), `Uuid`.
    I128,
    /// 16-byte calendar + time [`Interval`] (`docs/internals/sql-and-types.md`).
    Interval,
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
    /// Compact binary PostgreSQL array (`docs/internals/sql-and-types.md`).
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
    /// [`DataType::Interval`].
    Interval,
    /// [`DataType::Time`].
    Time,
    /// [`DataType::Bytes`].
    Bytes,
    /// [`DataType::Uuid`].
    Uuid,
    /// [`DataType::Enum`] (`docs/internals/sql-and-types.md`).
    Enum,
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
    /// A 16-byte calendar + time interval ([`PhysicalType::Interval`]; `docs/internals/sql-and-types.md`).
    Interval(Interval),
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
    /// Compact binary array (`docs/internals/sql-and-types.md`).
    Array(&'a crate::array_val::ArrayVal),
}

/// An exact decimal value: `units × 10^-scale`, at most 38 digits (docs/internals/sql-and-types.md).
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
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Decimal {
    #[inline]
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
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
    core::str::from_utf8(bytes).map_err(|e| Error::InvalidEncoding {
        message: format!("invalid byte sequence for encoding \"UTF8\" in {context}: {e}"),
    })
}

/// Fewest fractional digits of a decimal quotient (PostgreSQL's `NUMERIC_MIN_SIG_DIGITS`),
/// fixed per expression so every quotient of one expression has one scale (docs/internals/sql-and-types.md).
pub const MIN_DIV_SCALE: u8 = 16;

/// Binary arithmetic operator for [`Value::eval_numeric_arith`] (docs/internals/sql-and-types.md type dispatch).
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

/// PostgreSQL 3-tier SQL coercion context (`parse_coerce.c`; `docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoercionContext {
    /// Implicit coercion in expressions, operators, `CASE`/`COALESCE`/`UNION`.
    Implicit,
    /// Assignment coercion in `INSERT`, `UPDATE`, `ON CONFLICT`, `DEFAULT`, `COPY`.
    Assignment,
    /// Explicit `CAST(x AS T)` / `x::T`.
    Explicit,
}

impl CoercionContext {
    /// Returns whether a coercion permitted at `required` context is allowed in `self`.
    #[inline]
    #[must_use]
    pub const fn allows(self, required: Self) -> bool {
        matches!(
            (self, required),
            (Self::Implicit, Self::Implicit)
                | (Self::Assignment, Self::Implicit | Self::Assignment)
                | (Self::Explicit, _)
        )
    }
}

/// Outcome of rewriting a column comparison `col <op> val` into the column's own [`DataType`]
/// for index / primary-key / zone-map pushdown (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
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
