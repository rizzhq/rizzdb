//! [`DataType`] predicates, physical mappings, aggregate types, and literal parsing (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use crate::error::{Error, Result};
use crate::value::{F64, Json, Value};

use super::avg::avg_scale;
use super::decimal::MAX_UNITS_U128;
use super::value_wire::hex_nibble;
use super::{
    ArrayElemType, DataType, Date, Decimal, Interval, MAX_DECIMAL_PRECISION,
    MAX_NARROW_DECIMAL_PRECISION, MAX_NARROW_UNITS, MIN_DIV_SCALE, NumericOp, POW10, PhysicalType,
    TimeMicros, TimestampMicros, TypeKind, invalid_value, max_units, parse_uuid_bytes,
};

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

    /// Whether this type is a calendar/clock temporal type (`Date`, `Timestamp`, `Timestamptz`, or `Time`).
    #[inline]
    pub const fn is_temporal(self) -> bool {
        matches!(
            self,
            DataType::Date | DataType::Timestamp | DataType::Timestamptz | DataType::Time
        )
    }

    /// Whether this type can participate in SQL arithmetic operators (`+`, `-`, `*`, `/`, `%`).
    #[inline]
    pub const fn is_arith_operand(self) -> bool {
        self.is_numeric() || self.is_temporal() || matches!(self, DataType::Interval)
    }

    /// The physical type (docs/internals/sql-and-types.md): narrow decimals (`p ≤ 18`) use `I64`, wide
    /// decimals (`19 ≤ p ≤ 38`) and `Uuid` use `I128`, narrow integers use `I16`/`I32`, `Float32`
    /// uses `F32`, `Interval` uses `Interval` (`docs/internals/sql-and-types.md`), `Enum` uses `I64` (`docs/internals/sql-and-types.md`).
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
            | DataType::Timestamptz
            | DataType::Time
            | DataType::Enum(_) => PhysicalType::I64,
            DataType::Interval => PhysicalType::Interval,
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
    /// `i64` for `Int64` and `Enum`, `±(10^p − 1)` units for narrow `Decimal(p, s)` (`p ≤ 18`),
    /// the day and microsecond numbers of 0001-01-01..=9999-12-31 for `Date` and `Timestamp`, and
    /// `0..=86_400_000_000` for `Time`. `None` for other types (including wide `Decimal`s with
    /// `p > 18`) and for an invalid `Decimal` ([`DataType::is_valid`]).
    pub const fn i64_range(self) -> Option<(i64, i64)> {
        match self {
            DataType::Int16 => Some((i16::MIN as i64, i16::MAX as i64)),
            DataType::Int32 => Some((i32::MIN as i64, i32::MAX as i64)),
            DataType::Int64 | DataType::Enum(_) => Some((i64::MIN, i64::MAX)),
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
            DataType::Time => Some((TimeMicros::MIN.0, TimeMicros::MAX.0)),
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
            DataType::Interval => TypeKind::Interval,
            DataType::Time => TypeKind::Time,
            DataType::Bytes => TypeKind::Bytes,
            DataType::Enum(_) => TypeKind::Enum,
        }
    }

    /// PostgreSQL internal short type name (`int2`, `int4`, `int8`, `float4`, `float8`, `bool`,
    /// `numeric`, ...), used for `FigureColname` default names of `CAST` expressions (`docs/internals/sql-and-types.md`,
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
            DataType::Interval => "interval",
            DataType::Time => "time",
            DataType::Enum(_) => "enum",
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
                ArrayElemType::Interval => "_interval",
                ArrayElemType::Time => "_time",
                ArrayElemType::Enum(_) => "_enum",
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
    /// scale and at most its precision in digits, for enums matching `EnumTypeId`, for arrays
    /// matching element type (dates, timestamps, times, intervals, and UUIDs are validated at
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
            | (DataType::Interval, Value::Interval(_))
            | (DataType::Time, Value::Time(_))
            | (DataType::Bytes, Value::Bytes(_)) => true,
            (DataType::Enum(id), Value::Enum(ev)) => ev.type_id == id,
            (DataType::Array(elem), Value::Array(arr)) => arr.matches_elem_type(elem),
            (DataType::Decimal { precision, scale }, Value::Decimal(d)) => {
                max_units(precision, scale).is_some_and(|m| {
                    d.scale == scale && d.units().unsigned_abs() <= m.unsigned_abs()
                })
            }
            _ => false,
        }
    }

    /// Whether the type can be a primary-key column (docs/internals/storage-and-wal.md, docs/internals/sql-and-types.md): `Int16`,
    /// `Int32`, `Int64`, `Bool`, `Text`, `Decimal`, `Date`, `Timestamp`, `Time`, `Uuid`,
    /// `Timestamptz`, `Enum`.
    pub fn is_key_type(self) -> bool {
        !matches!(
            self,
            DataType::Float32
                | DataType::Float64
                | DataType::Json
                | DataType::Bytes
                | DataType::Interval
                | DataType::Array(_)
        )
    }

    /// Whether the type can be a bitmap-index column: the key types.
    pub fn is_index_type(self) -> bool {
        self.is_key_type()
    }

    /// Whether a bitmap-index position on a column of the type can be banded (docs/internals/indexes-and-segments.md decision
    /// 3): `Int16`, `Int32`, `Int64`, `Decimal`, `Date`, `Timestamp`, `Timestamptz`, `Time`.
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
                | DataType::Time
        )
    }

    /// Whether the type can be a column of an ordered index (`ADR-0029`, `docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`,
    /// `docs/internals/sql-and-types.md`): the key types, `Float32`/`Float64`, `Interval`, and `Array(T)` where `T != Json`.
    pub fn is_ordered_index_type(self) -> bool {
        self.is_key_type()
            || matches!(
                self,
                DataType::Float32 | DataType::Float64 | DataType::Interval
            )
            || matches!(self, DataType::Array(elem) if !matches!(elem, ArrayElemType::Json))
    }

    /// Whether `DATE_TRUNC(unit, x)` is `IMMUTABLE` on an argument of this type (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub const fn is_immutable_date_trunc_arg(self) -> bool {
        matches!(self, DataType::Timestamp | DataType::Interval)
    }

    /// Whether `EXTRACT` / `DATE_PART` is `IMMUTABLE` on an argument of this type (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub const fn is_immutable_extract_arg(self) -> bool {
        matches!(
            self,
            DataType::Date | DataType::Timestamp | DataType::Time | DataType::Interval
        )
    }

    /// Whether `x AT TIME ZONE tz` is `IMMUTABLE` on an argument of this type (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub const fn is_immutable_at_time_zone_arg(self) -> bool {
        matches!(self, DataType::Timestamp | DataType::Timestamptz)
    }

    /// Whether `DATE_BIN(stride, source, origin)` is `IMMUTABLE` for `(source, origin)` types
    /// (`docs/internals/indexes-and-segments.md`, matching PostgreSQL 19 `pg_proc.dat`: only `(Timestamptz, Timestamptz)`,
    /// `(Timestamp, Timestamp | Date)`, and `(Date, Timestamp)` are immutable; mixed `Timestamptz`
    /// with `Timestamp | Date` and `(Date, Date)` depend on session `TimeZone`).
    #[must_use]
    pub const fn is_immutable_date_bin_pair(self, other: DataType) -> bool {
        matches!(
            (self, other),
            (DataType::Timestamptz, DataType::Timestamptz)
                | (DataType::Timestamp, DataType::Timestamp | DataType::Date)
                | (DataType::Date, DataType::Timestamp)
        )
    }

    /// Whether a direct string-literal cast (`DATE '...'`, `TIMESTAMPTZ '...'`, etc.) to this
    /// temporal type may be constant-folded at DDL bind time (`docs/internals/sql-and-types.md`, `docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub const fn is_temporal_literal_cast_target(self) -> bool {
        matches!(
            self,
            DataType::Date
                | DataType::Time
                | DataType::Timestamp
                | DataType::Timestamptz
                | DataType::Interval
        )
    }

    /// Whether a direct string-literal cast to this temporal type is independent of session
    /// `TimeZone` (`docs/internals/sql-and-types.md`, `docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub const fn is_tz_invariant_temporal_literal_cast_target(self) -> bool {
        matches!(
            self,
            DataType::Date | DataType::Time | DataType::Timestamp | DataType::Interval
        )
    }

    /// Whether a direct unbounded string-literal cast (`'...'::type`) to this scalar type is
    /// independent of session `TimeZone` and may be constant-folded into a typed [`Value`]
    /// literal (`docs/internals/sql-and-types.md`, `docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub const fn is_tz_invariant_text_literal_cast_target(self) -> bool {
        self.is_tz_invariant_temporal_literal_cast_target()
            || matches!(
                self,
                DataType::Float32
                    | DataType::Float64
                    | DataType::Bytes
                    | DataType::Uuid
                    | DataType::Json
            )
    }

    /// Whether casting this type to `UnboundedNumeric` is `IMMUTABLE` (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub const fn is_immutable_numeric_cast_source(self) -> bool {
        matches!(
            self,
            DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::Float32
                | DataType::Float64
                | DataType::Decimal { .. }
                | DataType::Text
        )
    }

    /// Whether implicit text formatting of this type depends on session `TimeZone`, `DateStyle`,
    /// or mutable `EnumDef` labels (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub const fn is_non_immutable_text_format(self) -> bool {
        matches!(
            self,
            DataType::Timestamptz
                | DataType::Date
                | DataType::Timestamp
                | DataType::Interval
                | DataType::Enum(_)
                | DataType::Array(_)
        )
    }

    /// Whether casting `self` to `target` is `IMMUTABLE` under PostgreSQL 19
    /// (`docs/internals/indexes-and-segments.md`).
    ///
    /// Exhaustively classifies every [`DataType`] variant without a `_ => true` wildcard so adding
    /// a new type requires an explicit compile-time immutability decision.
    #[must_use]
    pub fn is_immutable_cast_to(self, target: DataType) -> bool {
        if self == target {
            return true;
        }
        #[derive(Clone, Copy)]
        enum CastClass {
            Pure,
            Text,
            DateOrTimestampOrInterval,
            Time,
            Timestamptz,
            Enum,
            Array(ArrayElemType),
        }
        let classify = |dt: DataType| match dt {
            DataType::Bool
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Float32
            | DataType::Float64
            | DataType::Decimal { .. }
            | DataType::Bytes
            | DataType::Uuid
            | DataType::Json => CastClass::Pure,
            DataType::Text => CastClass::Text,
            DataType::Date | DataType::Timestamp | DataType::Interval => {
                CastClass::DateOrTimestampOrInterval
            }
            DataType::Time => CastClass::Time,
            DataType::Timestamptz => CastClass::Timestamptz,
            DataType::Enum(_) => CastClass::Enum,
            DataType::Array(elem) => CastClass::Array(elem),
        };
        match (classify(self), classify(target)) {
            (CastClass::Array(a), CastClass::Array(b)) => {
                a.to_data_type().is_immutable_cast_to(b.to_data_type())
            }
            // Enum casts depend on mutable EnumDef labels.
            (
                CastClass::Enum,
                CastClass::Pure
                | CastClass::Text
                | CastClass::DateOrTimestampOrInterval
                | CastClass::Time
                | CastClass::Timestamptz
                | CastClass::Enum
                | CastClass::Array(_),
            )
            | (
                CastClass::Pure
                | CastClass::Text
                | CastClass::DateOrTimestampOrInterval
                | CastClass::Time
                | CastClass::Timestamptz
                | CastClass::Array(_),
                CastClass::Enum,
            ) => false,
            // Array <-> non-Array casts (including Array <-> Text) depend on element I/O.
            (
                CastClass::Array(_),
                CastClass::Pure
                | CastClass::Text
                | CastClass::DateOrTimestampOrInterval
                | CastClass::Time
                | CastClass::Timestamptz,
            )
            | (
                CastClass::Pure
                | CastClass::Text
                | CastClass::DateOrTimestampOrInterval
                | CastClass::Time
                | CastClass::Timestamptz,
                CastClass::Array(_),
            ) => false,
            // Timestamptz <-> Date/Timestamp/Time/Text depends on session TimeZone.
            (
                CastClass::Timestamptz,
                CastClass::DateOrTimestampOrInterval | CastClass::Time | CastClass::Text,
            )
            | (
                CastClass::DateOrTimestampOrInterval | CastClass::Time | CastClass::Text,
                CastClass::Timestamptz,
            ) => false,
            // Date/Timestamp/Interval -> Text and Text -> Date/Timestamp/Time/Interval depend on
            // DateStyle / IntervalStyle / TimeZone.
            (CastClass::DateOrTimestampOrInterval, CastClass::Text)
            | (CastClass::Text, CastClass::DateOrTimestampOrInterval | CastClass::Time) => false,
            // Timezone- and style-invariant scalar casts.
            (
                CastClass::Pure,
                CastClass::Pure
                | CastClass::Text
                | CastClass::DateOrTimestampOrInterval
                | CastClass::Time
                | CastClass::Timestamptz,
            )
            | (CastClass::Text, CastClass::Pure | CastClass::Text)
            | (
                CastClass::DateOrTimestampOrInterval,
                CastClass::Pure | CastClass::DateOrTimestampOrInterval | CastClass::Time,
            )
            | (
                CastClass::Time,
                CastClass::Pure
                | CastClass::Text
                | CastClass::DateOrTimestampOrInterval
                | CastClass::Time,
            )
            | (CastClass::Timestamptz, CastClass::Pure | CastClass::Timestamptz) => true,
        }
    }

    /// Whether comparing `self` with `other` depends on session `TimeZone` (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub const fn is_tz_dependent_cmp_with(self, other: DataType) -> bool {
        match (self, other) {
            (DataType::Timestamptz, DataType::Date | DataType::Timestamp)
            | (DataType::Date | DataType::Timestamp, DataType::Timestamptz) => true,
            (DataType::Array(a), DataType::Array(b)) => {
                a.to_data_type().is_tz_dependent_cmp_with(b.to_data_type())
            }
            _ => false,
        }
    }

    /// Whether two scalar types are safe to compare in 3VL implication (`docs/internals/sql-and-types.md`, `docs/internals/indexes-and-segments.md`):
    /// rejects cross-family numeric pairs across `{Int*}`, `{Decimal}`, and `{Float*}`, and
    /// rejects timezone-dependent `(Timestamptz, Date | Timestamp)` pairs.
    #[must_use]
    pub const fn is_safe_implication_cmp_pair(self, other: DataType) -> bool {
        !matches!(
            (self, other),
            (
                DataType::Int16 | DataType::Int32 | DataType::Int64,
                DataType::Decimal { .. } | DataType::Float32 | DataType::Float64,
            ) | (
                DataType::Decimal { .. },
                DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::Float32
                    | DataType::Float64,
            ) | (
                DataType::Float32 | DataType::Float64,
                DataType::Int16 | DataType::Int32 | DataType::Int64 | DataType::Decimal { .. },
            ) | (DataType::Timestamptz, DataType::Date | DataType::Timestamp)
                | (DataType::Date | DataType::Timestamp, DataType::Timestamptz)
        )
    }

    /// Whether arithmetic between `self` and `other` depends on session `TimeZone` (`docs/internals/indexes-and-segments.md`).
    #[must_use]
    pub const fn is_tz_dependent_arith_with(self, other: DataType) -> bool {
        matches!(
            (self, other),
            (
                DataType::Timestamptz,
                DataType::Interval | DataType::Date | DataType::Timestamp
            ) | (
                DataType::Interval | DataType::Date | DataType::Timestamp,
                DataType::Timestamptz
            )
        )
    }

    /// Whether values of the type have an order queries may use (`<`, `ORDER BY`, `MIN`):
    /// every type except `Json`, `Bytes`, and `Array(Json)` (`docs/internals/sql-and-types.md`).
    pub fn is_orderable(self) -> bool {
        !matches!(
            self,
            DataType::Json | DataType::Bytes | DataType::Array(ArrayElemType::Json)
        )
    }

    /// Whether values of `a` and `b` may be compared when a query is built: same kind and,
    /// for decimals, the same scale; for enums and enum arrays, the same `EnumTypeId`.
    pub fn comparable(a: DataType, b: DataType) -> bool {
        match (a, b) {
            (DataType::Decimal { scale: x, .. }, DataType::Decimal { scale: y, .. }) => x == y,
            (DataType::Enum(x), DataType::Enum(y)) => x == y,
            (DataType::Array(ArrayElemType::Enum(x)), DataType::Array(ArrayElemType::Enum(y))) => {
                x == y
            }
            (DataType::Array(ArrayElemType::Enum(_)), DataType::Array(_))
            | (DataType::Array(_), DataType::Array(ArrayElemType::Enum(_))) => false,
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

    /// Whether this type is fixed-point [`DataType::Decimal`] (`docs/internals/sql-and-types.md`).
    pub const fn is_decimal(self) -> bool {
        matches!(self, DataType::Decimal { .. })
    }

    /// Returns the referenced [`crate::EnumTypeId`] if this type is `Enum(id)` or `Array(Enum(id))`
    /// (`docs/internals/sql-and-types.md`).
    #[inline]
    #[must_use]
    pub const fn enum_type_id(self) -> Option<crate::ids::EnumTypeId> {
        match self {
            DataType::Enum(id) | DataType::Array(ArrayElemType::Enum(id)) => Some(id),
            _ => None,
        }
    }

    /// Whether two distinct types participate in SQL mixed-type comparisons (`sql_cmp_mixed`:
    /// numeric pairs and `Date` vs `Timestamp`; `docs/internals/sql-and-types.md`).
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

    /// Whether both types are `Decimal` and `self`'s scale is at least `other`'s (`docs/internals/sql-and-types.md`).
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
    /// infallible at runtime (`docs/internals/sql-and-types.md`).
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
            (DataType::Enum(a), DataType::Enum(b)) => a.get() == b.get(),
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
    /// docs/internals/sql-and-types.md): exact equality for non-numeric types, integer widening `Int16 -> Int32 -> Int64`,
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

    /// Returns the scale if `self` is a `Decimal` type, or `None` otherwise (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub const fn decimal_scale(self) -> Option<u8> {
        match self {
            DataType::Decimal { scale, .. } => Some(scale),
            _ => None,
        }
    }

    /// Whether `self` is `Timestamp` or `Timestamptz` (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub const fn is_timestamp_like(self) -> bool {
        matches!(self, DataType::Timestamp | DataType::Timestamptz)
    }

    /// Canonical `TIMESTAMP` (without time zone) [`DataType`] (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub const fn timestamp_type() -> Self {
        DataType::Timestamp
    }

    /// Canonical `DATE` [`DataType`] (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub const fn date_type() -> Self {
        DataType::Date
    }

    /// Result column [`DataType`] of `generate_series(start, stop [, step])` (`docs/internals/sql-and-types.md`).
    ///
    /// Integer-only arguments return `Int64` if any argument is `Int64`, else `Int32`. When any
    /// argument is `Decimal` (with integer or decimal siblings), returns `Decimal(38, max_scale)`
    /// so intermediate stepping preserves every argument's scale without premature precision loss.
    #[must_use]
    pub fn generate_series_type(args: &[Option<DataType>]) -> DataType {
        // Temporal generate_series: `(timestamp|timestamptz|date, stop, interval)`.
        if args.len() == 3
            && (matches!(args[2], Some(DataType::Interval))
                || matches!(
                    args[0],
                    Some(DataType::Timestamp | DataType::Timestamptz | DataType::Date)
                )
                || matches!(
                    args[1],
                    Some(DataType::Timestamp | DataType::Timestamptz | DataType::Date)
                ))
        {
            if matches!(args[0], Some(DataType::Timestamptz))
                || matches!(args[1], Some(DataType::Timestamptz))
                || (matches!(args[0], Some(DataType::Date))
                    && matches!(args[1], Some(DataType::Date)))
            {
                return DataType::Timestamptz;
            }
            return DataType::Timestamp;
        }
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

    /// Output [`DataType`] of `self op other` (`docs/internals/sql-and-types.md`, `ADR-0058`, `docs/internals/sql-and-types.md`). Integer
    /// arithmetic preserves the wider operand width (`int2 op int2 -> int2`, `int4 op int4 -> int4`,
    /// `int8 op int8 -> int8`); `float4 op float4 -> float4`, while mixed `int*`/`numeric` with
    /// `float4` widens to `float8` (matching PostgreSQL). Also handles PostgreSQL temporal and
    /// interval arithmetic. A decimal result states the scale every value of the operation has
    /// ([`Value::eval_numeric_arith`]).
    pub fn arith_result(self, other: DataType, op: NumericOp) -> Option<DataType> {
        match (self, other, op) {
            // Date / Timestamp / Timestamptz / Time / Interval arithmetic (docs/internals/sql-and-types.md).
            (DataType::Date, DataType::Interval, NumericOp::Add | NumericOp::Sub)
            | (DataType::Interval, DataType::Date, NumericOp::Add)
            | (DataType::Date, DataType::Time, NumericOp::Add)
            | (DataType::Time, DataType::Date, NumericOp::Add)
            | (DataType::Timestamp, DataType::Interval, NumericOp::Add | NumericOp::Sub)
            | (DataType::Interval, DataType::Timestamp, NumericOp::Add) => {
                Some(DataType::Timestamp)
            }
            (DataType::Timestamptz, DataType::Interval, NumericOp::Add | NumericOp::Sub)
            | (DataType::Interval, DataType::Timestamptz, NumericOp::Add) => {
                Some(DataType::Timestamptz)
            }
            (
                DataType::Timestamp | DataType::Timestamptz,
                DataType::Timestamp | DataType::Timestamptz,
                NumericOp::Sub,
            )
            | (DataType::Date, DataType::Timestamp | DataType::Timestamptz, NumericOp::Sub)
            | (DataType::Timestamp | DataType::Timestamptz, DataType::Date, NumericOp::Sub)
            | (DataType::Time, DataType::Time, NumericOp::Sub)
            | (DataType::Interval, DataType::Interval, NumericOp::Add | NumericOp::Sub) => {
                Some(DataType::Interval)
            }
            (DataType::Time, DataType::Interval, NumericOp::Add | NumericOp::Sub)
            | (DataType::Interval, DataType::Time, NumericOp::Add) => Some(DataType::Time),
            (DataType::Interval, rhs, NumericOp::Mul | NumericOp::Div) if rhs.is_numeric() => {
                Some(DataType::Interval)
            }
            (lhs, DataType::Interval, NumericOp::Mul) if lhs.is_numeric() => {
                Some(DataType::Interval)
            }
            (
                DataType::Date,
                DataType::Int16 | DataType::Int32,
                NumericOp::Add | NumericOp::Sub,
            )
            | (DataType::Int16 | DataType::Int32, DataType::Date, NumericOp::Add) => {
                Some(DataType::Date)
            }
            (DataType::Date, DataType::Date, NumericOp::Sub) => Some(DataType::Int32),
            _ => {
                // PostgreSQL widens mixed integer/numeric + float4 arithmetic to float8.
                if (self == DataType::Float32 && other != DataType::Float32 && other.is_numeric())
                    || (other == DataType::Float32
                        && self != DataType::Float32
                        && self.is_numeric())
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
                        let scale = s1.saturating_add(s2).min(s1.max(s2).max(MIN_DIV_SCALE));
                        let precision = p1
                            .saturating_add(p2)
                            .clamp(scale.max(1), MAX_DECIMAL_PRECISION);
                        Some(DataType::Decimal {
                            precision: widened_decimal_precision(precision),
                            scale,
                        })
                    }
                    NumericOp::Div => {
                        let scale = s1.max(s2).clamp(MIN_DIV_SCALE, MAX_DECIMAL_PRECISION);
                        Some(DataType::Decimal {
                            precision: MAX_DECIMAL_PRECISION,
                            scale,
                        })
                    }
                }
            }
        }
    }

    /// Output [`DataType`] of `ROUND(x[, digits])` / `FLOOR(x)` / `CEIL(x)` (`docs/internals/sql-and-types.md`).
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
            Value::Interval(_) => DataType::Interval,
            Value::Time(_) => DataType::Time,
            Value::Bytes(_) => DataType::Bytes,
            Value::Uuid(_) => DataType::Uuid,
            Value::Enum(ev) => DataType::Enum(ev.type_id),
            Value::Array(a) => DataType::Array(a.elem_type()),
        })
    }

    /// The result type of `SUM` over the type (`docs/internals/sql-and-types.md`, `ADR-0058`, `docs/internals/sql-and-types.md`):
    /// `Int16`/`Int32`/`Int64` → `Int64`, `Float32` → `Float32`, `Float64` → `Float64`,
    /// narrow `Decimal(p ≤ 18, s)` → `Decimal(18, s)`, wide `Decimal(p > 18, s)` → `Decimal(38, s)`,
    /// `Interval` → `Interval`; `None` where `SUM` is rejected.
    pub fn sum_type(self) -> Option<DataType> {
        match self {
            DataType::Int16 | DataType::Int32 | DataType::Int64 => Some(DataType::Int64),
            DataType::Float32 | DataType::Float64 | DataType::Interval => Some(self),
            DataType::Decimal { precision, scale } => Some(DataType::Decimal {
                precision: widened_decimal_precision(precision),
                scale,
            }),
            _ => None,
        }
    }

    /// The result type of `AVG` over the type: `Decimal(38, avg_scale(p, s))` for
    /// `Decimal(p, s)`, `Float64` for all integer and floating-point types, `Interval` for
    /// `Interval`; `None` where `AVG` is rejected (`docs/internals/sql-and-types.md`, `ADR-0058`, `docs/internals/sql-and-types.md`).
    pub fn avg_type(self) -> Option<DataType> {
        match self {
            DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Float32
            | DataType::Float64 => Some(DataType::Float64),
            DataType::Interval => Some(DataType::Interval),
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
                kind: crate::QueryErrorKind::Syntax,
                message: format!("SUM({t:?}) has no integer sum"),
            }),
        }
    }

    /// Stage-1 widened `SUM` output type for `PreAggJoin` pushdown (`docs/internals/sql-and-types.md`, `ADR-0079`):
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
    /// pre-aggregation without risking premature 38-digit overflow (`docs/internals/sql-and-types.md`).
    pub fn is_wide_decimal(self) -> bool {
        matches!(
            self,
            DataType::Decimal { precision, .. } if precision > MAX_NARROW_DECIMAL_PRECISION
        )
    }

    /// Finalizes a accumulated `SUM` [`Value`] against this target output type (`docs/internals/sql-and-types.md`):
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
    /// (`docs/internals/sql-and-types.md`).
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
                None => {
                    return sum as f64
                        / (count as f64 * crate::f64_math::pow10_i32(i32::from(scale)));
                }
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
    /// fits in `i128`, and converts the exact 192-bit total once otherwise (`docs/internals/sql-and-types.md`).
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
                let scale_f = POW10.get(usize::from(scale)).map_or_else(
                    || crate::f64_math::pow10_i32(i32::from(scale)),
                    |p| p.unsigned_abs() as f64,
                );
                sum_f / (count as f64 * scale_f)
            }
            _ => sum_f / (count as f64),
        }
    }

    /// Builds an `AVG` result [`crate::batch::Column`] from non-null `(sum, count)` pairs
    /// (`docs/internals/sql-and-types.md`): returns a harmonized `Decimal(38, col_scale)` column for `Decimal` inputs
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
    /// sums (`docs/internals/sql-and-types.md`): returns a harmonized `Decimal(38, col_scale)` column for `Decimal`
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
        self.parse_value_in_tz(text, &super::TimeZone::UTC)
    }

    /// Parses `text` as a value of this type using `tz` for `TIMESTAMPTZ` and `TIMESTAMPTZ[]`
    /// literals without an explicit offset (`docs/internals/sql-and-types.md`).
    pub fn parse_value_in_tz(self, text: &str, tz: &super::TimeZone) -> Result<Value> {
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
            DataType::Timestamptz => Value::Timestamptz(TimestampMicros::parse_pg_tz_in(text, tz)?),
            DataType::Interval => Value::Interval(Interval::parse(text)?),
            DataType::Time => Value::Time(TimeMicros::parse(text)?),
            DataType::Uuid => Value::Uuid(parse_uuid_bytes(text)?),
            DataType::Enum(_) => {
                return Err(invalid_value(
                    "enum literal parsing requires catalog lookup (EnumDef::parse_value)",
                ));
            }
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
            DataType::Array(elem) => Value::Array(crate::array_val::ArrayVal::parse_pg_text_in_tz(
                elem, text, tz,
            )?),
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
                if matches!(e.kind(), core::num::IntErrorKind::PosOverflow) {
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
                core::num::IntErrorKind::PosOverflow | core::num::IntErrorKind::NegOverflow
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
    /// excess fractional digits half away from zero per SQL / PostgreSQL (`docs/internals/sql-and-types.md`) and
    /// rejects integer overflow with [`Error::NumericOverflow`]; for `Bool`, accepts PostgreSQL
    /// boolean text literals via [`Self::parse_pg_bool`]; for `Bytes`, parses PostgreSQL `bytea`
    /// hex/escape syntax via [`Self::parse_pg_bytea`]; for integer and float types, accepts
    /// trimmed PG literals including `NaN`/`Infinity`/`-Infinity` and range-checks `Int16`/`Int32`;
    /// delegates to [`Self::parse_value`] for all other types.
    pub fn parse_assignment_value(self, text: &str) -> Result<Value> {
        self.parse_assignment_value_in_tz(text, &super::TimeZone::UTC)
    }

    /// Parses `text` as a SQL assignment/cast value of this type using `tz` for `TIMESTAMPTZ`
    /// and `TIMESTAMPTZ[]` literals (`docs/internals/sql-and-types.md`).
    pub fn parse_assignment_value_in_tz(self, text: &str, tz: &super::TimeZone) -> Result<Value> {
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
            DataType::Timestamptz => {
                TimestampMicros::parse_pg_tz_in(text, tz).map(Value::Timestamptz)
            }
            DataType::Uuid => parse_uuid_bytes(text).map(Value::Uuid),
            _ => self.parse_value_in_tz(text, tz),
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

    /// Parses one PostgreSQL array element string according to `self` in `tz` (`docs/internals/sql-and-types.md`).
    pub fn parse_array_element_in_tz(self, text: &str, tz: &super::TimeZone) -> Result<Value> {
        match self {
            DataType::Decimal { .. } => Decimal::parse_untyped(text.trim()).map(Value::Decimal),
            other => other.parse_assignment_value_in_tz(text, tz),
        }
    }

    /// Parses one PostgreSQL array element string according to `self`, preserving full natural
    /// precision and scale for `NUMERIC[]` elements instead of rounding to `Decimal(38, 6)`
    /// (`docs/internals/sql-and-types.md`).
    pub fn parse_array_element(self, text: &str) -> Result<Value> {
        self.parse_array_element_in_tz(text, &super::TimeZone::UTC)
    }

    /// Parses a SQL text literal for comparison against a value of this type (e.g. `= ANY(array)`),
    /// preserving full untyped decimal scale for numeric comparisons and falling back to
    /// `Decimal` / `Float64` when an integer or `Decimal` LHS meets a wider numeric element
    /// (`docs/internals/sql-and-types.md`).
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
    /// (`docs/internals/sql-and-types.md`), and returning `Ok(None)` for non-decimal types.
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
}
