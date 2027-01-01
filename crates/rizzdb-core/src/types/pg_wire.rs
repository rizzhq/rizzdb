//! [`DataType`] PostgreSQL OID/typmod metadata, wire codecs, and coercion/pushdown rules (`docs/internals/sql-and-types.md`).

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

#[cfg(doc)]
use crate::error::Error;
use crate::error::Result;
use crate::value::{Json, Value};

use super::temporal::MICROS_PER_DAY;
use super::{
    ArrayElemType, CoercionContext, DataType, Date, Decimal, Interval, MAX_DECIMAL_PRECISION,
    POW10, TargetCmp, TimeMicros, TimestampMicros, decode_utf8_no_nul, invalid_value, max_units,
};

impl DataType {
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
            "INTERVAL" => Some(Self::Interval),
            "TIME" => Some(Self::Time),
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
            Self::Time => 1083,           // TIMEOID
            Self::Timestamp => 1114,      // TIMESTAMPOID
            Self::Timestamptz => 1184,    // TIMESTAMPTZOID
            Self::Interval => 1186,       // INTERVALOID
            Self::Decimal { .. } => 1700, // NUMERICOID
            Self::Uuid => 2950,           // UUIDOID
            Self::Enum(id) => id
                .checked_pg_oid()
                .expect("EnumTypeId is bounded by MAX_RAW"),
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
                ArrayElemType::Time => 1183,           // _time
                ArrayElemType::Timestamptz => 1185,    // _timestamptz
                ArrayElemType::Interval => 1187,       // _interval
                ArrayElemType::Decimal { .. } => 1231, // _numeric
                ArrayElemType::Uuid => 2951,           // _uuid
                ArrayElemType::Json => 199,            // _json
                ArrayElemType::Enum(id) => id
                    .checked_pg_array_oid()
                    .expect("EnumTypeId is bounded by MAX_RAW"),
            },
        }
    }

    /// Maps a PostgreSQL wire type OID to a RizzDB [`DataType`], if supported.
    pub fn from_pg_oid(oid: i32) -> Option<Self> {
        if oid >= super::ENUM_OID_BASE {
            let offset = (oid - super::ENUM_OID_BASE) as u32;
            let id = crate::ids::EnumTypeId::try_new(offset / 2)?;
            return Some(if offset.is_multiple_of(2) {
                Self::Enum(id)
            } else {
                Self::Array(ArrayElemType::Enum(id))
            });
        }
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
            1083 => Some(Self::Time),
            1114 => Some(Self::Timestamp),
            1115 => Some(Self::Array(ArrayElemType::Timestamp)),
            1182 => Some(Self::Array(ArrayElemType::Date)),
            1183 => Some(Self::Array(ArrayElemType::Time)),
            1184 => Some(Self::Timestamptz),
            1185 => Some(Self::Array(ArrayElemType::Timestamptz)),
            1186 => Some(Self::Interval),
            1187 => Some(Self::Array(ArrayElemType::Interval)),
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

    /// PostgreSQL `pg_type.typname` (`udt_name` in `information_schema.columns`, docs/internals/sql-and-types.md).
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
            Self::Interval => "interval",
            Self::Time => "time",
            Self::Uuid => "uuid",
            Self::Enum(_) => "enum",
            Self::Decimal { .. } => "numeric",
            Self::Array(_) => self.pg_short_name(),
        }
    }

    /// PostgreSQL `information_schema.columns.data_type` display spelling (docs/internals/sql-and-types.md).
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
            Self::Interval => "interval",
            Self::Time => "time without time zone",
            Self::Uuid => "uuid",
            Self::Enum(_) => "USER-DEFINED",
            Self::Decimal { .. } => "numeric",
            Self::Array(_) => "ARRAY",
        }
    }

    /// PostgreSQL `pg_attribute.atttypmod` (`-1` when unparameterized; `(precision << 16 | scale) + 4`
    /// for `Decimal`, matching PostgreSQL's `VARHDRSZ = 4` convention, docs/internals/sql-and-types.md).
    pub fn pg_typmod(self) -> i32 {
        match self {
            Self::Decimal { precision, scale } => {
                ((i32::from(precision) << 16) | i32::from(scale)) + 4
            }
            _ => -1,
        }
    }

    /// `(numeric_precision, numeric_scale)` for `information_schema.columns` (docs/internals/sql-and-types.md).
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
                | Self::Time
                | Self::Timestamp
                | Self::Timestamptz
                | Self::Enum(_)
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
            | Self::Time
            | Self::Timestamp
            | Self::Timestamptz
            | Self::Interval
            | Self::Uuid
            | Self::Enum(_) => "p",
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
            | Self::Enum(_)
            | Self::Text
            | Self::Json
            | Self::Bytes
            | Self::Array(_)
            | Self::Decimal { .. } => "i",
            Self::Int64
            | Self::Float64
            | Self::Time
            | Self::Timestamp
            | Self::Timestamptz
            | Self::Interval => "d",
        }
    }

    /// Implements PostgreSQL `pg_catalog.format_type(typid, typmod)` for built-in OIDs (docs/internals/sql-and-types.md).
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
            1083 => "time without time zone".to_owned(),
            1114 => "timestamp without time zone".to_owned(),
            1115 => "timestamp without time zone[]".to_owned(),
            1182 => "date[]".to_owned(),
            1183 => "time without time zone[]".to_owned(),
            1184 => "timestamp with time zone".to_owned(),
            1185 => "timestamp with time zone[]".to_owned(),
            1186 => "interval".to_owned(),
            1187 => "interval[]".to_owned(),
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

    /// Decodes a PostgreSQL v3 text parameter cell from an explicit wire type `oid` in `tz`
    /// (`docs/internals/sql-and-types.md`).
    pub fn decode_pg_text_oid_in_tz(
        oid: i32,
        text: &str,
        tz: &super::TimeZone,
    ) -> Option<Result<Value>> {
        if oid == 22 {
            return Some(crate::array::parse_pg_int2vector(text).map(Value::Array));
        }
        if oid == 30 {
            return Some(crate::array::parse_pg_oidvector(text).map(Value::Array));
        }
        Self::from_pg_oid(oid).map(|dt| dt.parse_pg_text_param_in_tz(text, tz))
    }

    /// Decodes a PostgreSQL v3 text parameter cell from an explicit wire type `oid` when the
    /// SQL statement did not constrain the parameter's exact [`DataType`]. Preserves the literal's
    /// fractional scale for `NUMERICOID` (1700). Returns `None` if `oid` is `0` or unrecognized.
    pub fn decode_pg_text_oid(oid: i32, text: &str) -> Option<Result<Value>> {
        Self::decode_pg_text_oid_in_tz(oid, text, &super::TimeZone::UTC)
    }

    /// Parses a PostgreSQL text-format bound parameter against an inferred column type in `tz`
    /// with enum catalog lookup (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
    pub fn parse_pg_text_param_with_enums(
        self,
        text: &str,
        tz: &super::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Result<Value> {
        match self {
            DataType::Enum(id) => {
                let def = enums(id)
                    .ok_or_else(|| invalid_value(format!("unknown enum type id {}", id.get())))?;
                def.parse_value(text)
            }
            DataType::Array(elem @ ArrayElemType::Enum(_)) => {
                crate::array_val::ArrayVal::parse_pg_text_with_enums(elem, text, tz, enums)
                    .map(Value::Array)
            }
            _ => self.parse_pg_text_param_in_tz(text, tz),
        }
    }

    /// Decodes a PostgreSQL text-format parameter when the client declared `oid` explicitly,
    /// supporting user-defined enums via `enums` (`docs/internals/sql-and-types.md`).
    pub fn decode_pg_text_oid_with_enums(
        oid: i32,
        text: &str,
        tz: &super::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Option<Result<Value>> {
        if let Some(dt @ (Self::Enum(_) | Self::Array(ArrayElemType::Enum(_)))) =
            Self::from_pg_oid(oid)
        {
            return Some(dt.parse_pg_text_param_with_enums(text, tz, enums));
        }
        Self::decode_pg_text_oid_in_tz(oid, text, tz)
    }

    /// Parses a PostgreSQL text-format bound parameter against an inferred column type in `tz`
    /// (`docs/internals/sql-and-types.md`).
    pub fn parse_pg_text_param_in_tz(self, text: &str, tz: &super::TimeZone) -> Result<Value> {
        match self {
            DataType::Decimal { .. } => Decimal::parse_untyped(text.trim()).map(Value::Decimal),
            _ => self.parse_assignment_value_in_tz(text, tz),
        }
    }

    /// Parses a PostgreSQL text-format bound parameter against an inferred column type.
    /// For `Decimal` columns, preserves the parameter's exact natural scale via
    /// [`Decimal::parse_untyped`] so `SELECT $1` does not pad to a synthetic scale, `WHERE`
    /// predicates remain lossless, and `INSERT`/`UPDATE` coerce to target `(precision, scale)`
    /// (`docs/internals/sql-and-types.md`).
    pub fn parse_pg_text_param(self, text: &str) -> Result<Value> {
        self.parse_pg_text_param_in_tz(text, &super::TimeZone::UTC)
    }

    /// Fixed PostgreSQL `RowDescription` type size (`-1` for variable-length types).
    pub fn pg_type_size(self) -> i16 {
        match self {
            Self::Bool => 1,
            Self::Int16 => 2,
            Self::Int32 | Self::Float32 | Self::Date | Self::Enum(_) => 4,
            Self::Int64 | Self::Float64 | Self::Time | Self::Timestamp | Self::Timestamptz => 8,
            Self::Uuid | Self::Interval => 16,
            Self::Text | Self::Json | Self::Bytes | Self::Decimal { .. } | Self::Array(_) => -1,
        }
    }

    /// Whether this type supports PostgreSQL v3 binary wire format in `RowDescription` / `DataRow`.
    pub fn pg_supports_binary(self) -> bool {
        true
    }

    /// Writes `val` in PostgreSQL v3 text wire format for this [`DataType`] in `tz` with enum
    /// catalog lookup (`docs/internals/sql-and-types.md`), returning `Ok(false)` for `Value::Null`
    /// and failing closed with [`Error::InvalidValue`] if an enum definition or label is missing.
    pub fn write_pg_text_value_with_enums(
        self,
        val: &Value,
        tz: &super::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        if *val == Value::Null {
            return Ok(false);
        }
        if let (Self::Timestamptz, Value::Timestamp(ts)) = (self, val) {
            out.extend_from_slice(ts.format_pg_tz_in(tz).as_bytes());
            return Ok(true);
        }
        val.try_write_pg_text_with_enums(tz, enums, out)
    }

    /// Writes `val` in PostgreSQL v3 text wire format for this [`DataType`] in `tz`, returning
    /// `false` for `Value::Null` (`docs/internals/sql-and-types.md`).
    pub fn write_pg_text_value_in_tz(
        self,
        val: &Value,
        tz: &super::TimeZone,
        out: &mut Vec<u8>,
    ) -> bool {
        if *val == Value::Null {
            return false;
        }
        if let (Self::Timestamptz, Value::Timestamp(ts)) = (self, val) {
            out.extend_from_slice(ts.format_pg_tz_in(tz).as_bytes());
            return true;
        }
        val.write_pg_text_in_tz(tz, out)
    }

    /// Writes `val` in PostgreSQL v3 text wire format for this [`DataType`], returning `false`
    /// for `Value::Null`.
    pub fn write_pg_text_value(self, val: &Value, out: &mut Vec<u8>) -> bool {
        self.write_pg_text_value_in_tz(val, &super::TimeZone::UTC, out)
    }

    /// Writes `val` in PostgreSQL v3 binary wire format for this [`DataType`] with enum catalog
    /// lookup (`docs/internals/sql-and-types.md`), returning `Ok(false)` for `Value::Null`.
    pub fn write_pg_binary_value_with_enums(
        self,
        val: &Value,
        enums: crate::ctx::EnumLookup<'_>,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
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
            if let Err(e) = arr.encode_pg_binary_with_enums(elem.to_data_type(), enums, out) {
                out.truncate(start);
                return Err(e);
            }
            return Ok(true);
        }
        val.try_write_pg_binary_with_enums(enums, out)
    }

    /// Writes `val` in PostgreSQL v3 binary wire format for this [`DataType`], returning
    /// `Ok(false)` for `Value::Null`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidValue`] if a structured array cell cannot be encoded in binary wire
    /// format (never falls back to raw UTF-8 text inside a binary `DataRow` cell).
    pub fn write_pg_binary_value(self, val: &Value, out: &mut Vec<u8>) -> Result<bool> {
        self.write_pg_binary_value_with_enums(val, &|_| None, out)
    }

    /// Decodes a PostgreSQL v3 binary parameter cell when the client declared `oid` explicitly,
    /// resolving user-defined enum labels via `enums` (`docs/internals/sql-and-types.md`).
    pub fn decode_pg_binary_oid_with_enums(
        oid: i32,
        bytes: &[u8],
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Option<Result<Value>> {
        if let Some(Self::Enum(id)) = Self::from_pg_oid(oid) {
            return Some(Self::Enum(id).decode_pg_binary_with_enums(bytes, enums));
        }
        if let Some(Self::Array(elem)) = Self::from_pg_oid(oid) {
            return Some(
                crate::array::decode_pg_binary_array_val_with_enums(
                    bytes,
                    Some(elem.to_data_type()),
                    enums,
                )
                .map(Value::Array),
            );
        }
        Self::decode_pg_binary_oid(oid, bytes)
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
            1083 => bytes
                .try_into()
                .map_err(|_| invalid_value("binary TIME expects 8 bytes"))
                .and_then(|arr: [u8; 8]| Value::time_micros(i64::from_be_bytes(arr))),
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
            1186 => bytes
                .try_into()
                .map(|arr: [u8; 16]| Value::Interval(Interval::from_pg_binary(arr)))
                .map_err(|_| invalid_value("binary INTERVAL expects 16 bytes")),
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
            Self::Time if bytes.len() == 8 => {
                let arr: [u8; 8] = bytes.try_into().expect("8 bytes");
                Value::time_micros(i64::from_be_bytes(arr))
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
            Self::Interval if bytes.len() == 16 => {
                let arr: [u8; 16] = bytes.try_into().expect("16 bytes");
                Ok(Value::Interval(Interval::from_pg_binary(arr)))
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

    /// Decodes a PostgreSQL v3 binary parameter cell according to this [`DataType`], resolving
    /// user-defined enum labels via `enums` (`docs/internals/sql-and-types.md`).
    pub fn decode_pg_binary_with_enums(
        self,
        bytes: &[u8],
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Result<Value> {
        match self {
            Self::Enum(id) => {
                let s = decode_utf8_no_nul(bytes, "binary enum")?;
                let def = enums(id)
                    .ok_or_else(|| invalid_value(format!("unknown enum type id {}", id.get())))?;
                def.parse_value(s)
            }
            Self::Array(elem @ ArrayElemType::Enum(_)) => {
                crate::array::decode_pg_binary_array_val_with_enums(
                    bytes,
                    Some(elem.to_data_type()),
                    enums,
                )
                .map(Value::Array)
            }
            _ => self.decode_pg_binary(bytes),
        }
    }

    /// Canonical PostgreSQL type display name (`pg_typeof` / `format_type`), resolving user-defined
    /// enum names via `enums` (`docs/internals/sql-and-types.md`).
    #[must_use]
    pub fn pg_type_display_with_enums(self, enums: crate::ctx::EnumLookup<'_>) -> String {
        match self {
            Self::Enum(id) => enums(id).map_or_else(
                || format!("enum_{}", id.get()),
                |def| {
                    if def.schema_name().eq_ignore_ascii_case("public") {
                        def.local_name().to_owned()
                    } else {
                        def.name.clone()
                    }
                },
            ),
            Self::Array(ArrayElemType::Enum(id)) => {
                format!("{}[]", Self::Enum(id).pg_type_display_with_enums(enums))
            }
            other => other.pg_type_name().to_owned(),
        }
    }

    /// PostgreSQL 3-tier type-coercion check (`parse_coerce.c`; `docs/internals/sql-and-types.md`).
    ///
    /// Derived directly from [`lookup_scalar_cast`] so static bind-time checks and
    /// [`crate::semantics::CastRegistry`] runtime dispatch cannot diverge.
    ///
    /// Note that untyped string literals (`unknown`) are parsed at bind time before this check;
    /// `from` here is always a concrete expression [`DataType`].
    #[must_use]
    pub fn can_coerce(from: DataType, to: DataType, ctx: CoercionContext) -> bool {
        lookup_scalar_cast(from, to).is_some_and(|desc| ctx.allows(desc.min_context))
    }

    /// Returns whether `ALTER TABLE ... ALTER COLUMN col TYPE target` is accepted without an
    /// explicit `USING` clause (PostgreSQL assignment coercion plus narrowing numeric and
    /// temporal conversions checked per-row during table rewrite).
    #[must_use]
    pub fn can_alter_type_implicitly(self, target: DataType) -> bool {
        if self == target || target == DataType::Text {
            return true;
        }
        if Self::can_coerce(self, target, CoercionContext::Assignment) {
            return true;
        }
        if self.is_numeric() && target.is_numeric() {
            return true;
        }
        matches!(
            (self, target),
            (
                DataType::Date | DataType::Timestamp | DataType::Timestamptz,
                DataType::Date | DataType::Timestamp | DataType::Timestamptz | DataType::Time
            )
        )
    }

    /// Checks whether an explicit `CAST(from AS target)` is legal at bind time (`docs/internals/sql-and-types.md`).
    ///
    /// Recurses structurally on [`crate::semantics::CastTarget`] without stripping
    /// [`crate::ColumnTypeBound`], matching [`crate::semantics::CastRegistry::cast`] exactly.
    #[must_use]
    pub fn can_cast_to(from: DataType, target: &crate::semantics::CastTarget) -> bool {
        use crate::semantics::CastTarget;
        match target {
            CastTarget::Scalar {
                data_type: DataType::Array(elem),
                ..
            } => match from {
                DataType::Text => {
                    Self::can_cast_to(DataType::Text, &CastTarget::scalar(elem.to_data_type()))
                }
                DataType::Array(src_elem) => Self::can_cast_to(
                    src_elem.to_data_type(),
                    &CastTarget::scalar(elem.to_data_type()),
                ),
                _ => false,
            },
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
            CastTarget::Array(inner) => {
                let mut leaf = inner.as_ref();
                while let CastTarget::Array(next) = leaf {
                    leaf = next.as_ref();
                }
                if matches!(leaf.output_data_type(), DataType::Array(_)) {
                    return false;
                }
                match from {
                    DataType::Text => Self::can_cast_to(DataType::Text, leaf),
                    DataType::Array(src_elem) => Self::can_cast_to(src_elem.to_data_type(), leaf),
                    _ => false,
                }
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
            DataType::Interval => Value::Interval(Interval::ZERO),
            DataType::Time => Value::Time(TimeMicros::MIN),
            DataType::Uuid => Value::Uuid([0u8; 16]),
            DataType::Enum(id) => Value::enum_val(id, crate::schema::ENUM_SORT_STEP),
            DataType::Array(elem) => Value::Array(crate::array_val::ArrayVal::empty(elem)),
        }
    }

    /// Whether `v` can be bound directly as a parameter of inferred type `self` without casting
    /// (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`): accepts `NULL`, any value admitted by `self`, and any
    /// `Value::Decimal` for a `Decimal` parameter (preserving natural scale).
    #[inline]
    #[must_use]
    pub fn admits_param(self, v: &Value) -> bool {
        *v == Value::Null
            || self.admits(v)
            || (matches!(self, DataType::Decimal { .. }) && matches!(v, Value::Decimal(_)))
    }

    /// Binds a runtime parameter value against inferred parameter type `self` (`docs/internals/sql-and-types.md`,
    /// `docs/internals/sql-and-types.md`).
    ///
    /// For `Decimal` parameters, preserves the caller's exact natural scale (and exact integer
    /// values as scale-0 `Decimal`) so `WHERE` predicates never silently round `10.555` to
    /// `10.56` or overflow narrow column precisions; DML assignment funnels still round and
    /// range-check on write.
    pub fn bind_param_value(self, v: Value) -> Result<Value> {
        self.bind_param_value_with_ctx(v, &super::TimeZone::UTC, &|_| None)
    }

    /// Context-aware variant of [`Self::bind_param_value`] that threads session `tz` and catalog
    /// `enums` so enum-to-text and timestamptz parameter casts resolve live labels and time zones.
    pub fn bind_param_value_with_ctx(
        self,
        v: Value,
        tz: &super::TimeZone,
        enums: crate::ctx::EnumLookup<'_>,
    ) -> Result<Value> {
        if v == Value::Null {
            return Ok(Value::Null);
        }
        if matches!(self, DataType::Decimal { .. }) {
            return v.cast_unbounded_numeric();
        }
        if self.admits(&v) {
            return Ok(v);
        }
        crate::semantics::CastRegistry::cast_scalar_with_enums(v, self, tz, Some(enums))
    }

    /// Human-readable SQL type name used in `EXPLAIN` output (`docs/internals/sql-and-types.md`).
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
            DataType::Interval => "INTERVAL".to_owned(),
            DataType::Time => "TIME".to_owned(),
            DataType::Uuid => "UUID".to_owned(),
            DataType::Enum(id) => format!("ENUM#{}", id.get()),
            DataType::Array(elem) => format!("{}[]", elem.to_data_type().display_sql()),
        }
    }

    /// Formats this data type as executable, re-bindable PostgreSQL SQL (`pg_get_indexdef`,
    /// `ALTER COLUMN TYPE`), emitting `JSONB` for [`DataType::Json`] and resolving user-defined
    /// `ENUM` types via `enums` (`docs/internals/sql-and-types.md`, `docs/internals/indexes-and-segments.md`).
    pub fn write_sql_type_with_enums(self, enums: crate::ctx::EnumLookup<'_>, out: &mut String) {
        use core::fmt::Write as _;
        match self {
            DataType::Int16 => out.push_str("SMALLINT"),
            DataType::Int32 => out.push_str("INT"),
            DataType::Int64 => out.push_str("BIGINT"),
            DataType::Float32 => out.push_str("REAL"),
            DataType::Float64 => out.push_str("DOUBLE PRECISION"),
            DataType::Bool => out.push_str("BOOL"),
            DataType::Text => out.push_str("TEXT"),
            DataType::Json => out.push_str("JSONB"),
            DataType::Bytes => out.push_str("BYTEA"),
            DataType::Decimal { precision, scale } => {
                let _ = write!(out, "NUMERIC({precision}, {scale})");
            }
            DataType::Date => out.push_str("DATE"),
            DataType::Timestamp => out.push_str("TIMESTAMP"),
            DataType::Timestamptz => out.push_str("TIMESTAMPTZ"),
            DataType::Interval => out.push_str("INTERVAL"),
            DataType::Time => out.push_str("TIME"),
            DataType::Uuid => out.push_str("UUID"),
            DataType::Enum(id) => {
                if let Some(def) = enums(id) {
                    out.push_str(&def.qualified_sql_name());
                } else {
                    let _ = write!(out, "ENUM#{}", id.get());
                }
            }
            DataType::Array(elem) => {
                elem.to_data_type().write_sql_type_with_enums(enums, out);
                out.push_str("[]");
            }
        }
    }

    /// Returns `true` when `CAST(x AS to)` is injective and strictly order-preserving for every
    /// value of `from` (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`), allowing planners to unwrap `CAST(col AS to)`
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
            // Only `DATE -> TIMESTAMP` is timezone-independent and strictly order-preserving;
            // conversions crossing `TIMESTAMPTZ` depend on session `TimeZone` (`docs/internals/sql-and-types.md`).
            (DataType::Date, DataType::Timestamp) => true,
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
            | (DataType::Interval, DataType::Interval)
            | (DataType::Time, DataType::Time)
            | (DataType::Uuid, DataType::Uuid) => true,
            (DataType::Enum(a), DataType::Enum(b)) => a.get() == b.get(),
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
    /// (`docs/internals/sql-and-types.md`, `docs/internals/sql-and-types.md`).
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
                Value::Timestamp(ts) => {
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
                _ => TargetCmp::Unusable,
            },
            _ => TargetCmp::Unusable,
        }
    }
}

/// Canonical runtime execution pathway for a legal scalar/array SQL cast
/// (`docs/internals/sql-and-types.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarCastPath {
    /// Source and target have the same concrete [`DataType`] (no-op).
    Identity,
    /// Numeric-to-numeric conversion (`Int16`/`Int32`/`Int64`/`Float32`/`Float64`/`Decimal`).
    Numeric,
    /// Explicit `Bool <-> {Int16, Int32, Int64}` conversion.
    BoolInt,
    /// Temporal conversions (`Date`/`Timestamp`/`Timestamptz`/`Time`/`Interval`).
    Temporal,
    /// Formatting any non-`Text` value to `Text` (including `Bytes -> Text` hex and `Enum -> Text`).
    ToText,
    /// Parsing `Text` into any target type.
    FromText,
    /// Explicit `{Int16, Int32, Int64, Float32, Float64, Bool} -> Json`.
    ToJson,
    /// Explicit `Json -> {Int16, Int32, Int64, Float32, Float64, Decimal, Bool}`.
    FromJson,
    /// Element-wise `Array(A) -> Array(B)` cast.
    ArrayElem,
}

/// Single-authority cast descriptor shared by static bind checks (`DataType::can_coerce`,
/// `DataType::can_cast_to`) and runtime execution (`CastRegistry`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CastDescriptor {
    /// Runtime execution pathway.
    pub path: ScalarCastPath,
    /// Minimum coercion context required for this cast (`Implicit` <= `Assignment` <= `Explicit`).
    pub min_context: CoercionContext,
}

/// Single source of truth for all scalar and array-element SQL casts (`docs/internals/sql-and-types.md`).
///
/// Both [`DataType::can_coerce`] / [`DataType::can_cast_to`] and [`crate::semantics::CastRegistry`]
/// derive directly from this table so static bind-time validation and runtime execution cannot
/// diverge.
#[must_use]
pub fn lookup_scalar_cast(from: DataType, to: DataType) -> Option<CastDescriptor> {
    let desc = |path, min_context| Some(CastDescriptor { path, min_context });

    // `ArrayVal` stores per-element decimal scale without a fixed `(precision, scale)` header, so
    // `Array(Decimal) -> Array(Decimal)` must always run element-wise rounding rather than no-op.
    if let (
        DataType::Array(ArrayElemType::Decimal { .. }),
        DataType::Array(ArrayElemType::Decimal { .. }),
    ) = (from, to)
    {
        let min_ctx = if from == to {
            CoercionContext::Implicit
        } else {
            CoercionContext::Assignment
        };
        return desc(ScalarCastPath::ArrayElem, min_ctx);
    }

    if from == to {
        return desc(ScalarCastPath::Identity, CoercionContext::Implicit);
    }

    match (from, to) {
        (DataType::Array(a), DataType::Array(b)) => {
            let elem_desc = lookup_scalar_cast(a.to_data_type(), b.to_data_type())?;
            let min_ctx = match elem_desc.min_context {
                CoercionContext::Implicit | CoercionContext::Assignment => {
                    CoercionContext::Assignment
                }
                CoercionContext::Explicit => CoercionContext::Explicit,
            };
            desc(ScalarCastPath::ArrayElem, min_ctx)
        }
        (DataType::Enum(_), DataType::Text) => {
            desc(ScalarCastPath::ToText, CoercionContext::Assignment)
        }
        (_, DataType::Text) => desc(ScalarCastPath::ToText, CoercionContext::Explicit),
        (DataType::Text, _) => desc(ScalarCastPath::FromText, CoercionContext::Explicit),
        (a, b) if a.is_numeric() && b.is_numeric() => {
            let min_ctx = if a.common_type(b) == Some(b) {
                CoercionContext::Implicit
            } else if a.is_integer() || !b.is_integer() {
                CoercionContext::Assignment
            } else {
                CoercionContext::Explicit
            };
            desc(ScalarCastPath::Numeric, min_ctx)
        }
        (DataType::Bool, b) if b.is_integer() => {
            desc(ScalarCastPath::BoolInt, CoercionContext::Explicit)
        }
        (a, DataType::Bool) if a.is_integer() => {
            desc(ScalarCastPath::BoolInt, CoercionContext::Explicit)
        }
        (DataType::Date, DataType::Timestamp | DataType::Timestamptz)
        | (DataType::Timestamp, DataType::Timestamptz)
        | (DataType::Timestamptz, DataType::Timestamp)
        | (DataType::Time, DataType::Interval) => {
            desc(ScalarCastPath::Temporal, CoercionContext::Implicit)
        }
        (DataType::Timestamp | DataType::Timestamptz, DataType::Time)
        | (DataType::Interval, DataType::Time) => {
            desc(ScalarCastPath::Temporal, CoercionContext::Assignment)
        }
        (DataType::Timestamp | DataType::Timestamptz, DataType::Date) => {
            desc(ScalarCastPath::Temporal, CoercionContext::Explicit)
        }
        (
            DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Float32
            | DataType::Float64
            | DataType::Bool,
            DataType::Json,
        ) => desc(ScalarCastPath::ToJson, CoercionContext::Explicit),
        (
            DataType::Json,
            DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::Float32
            | DataType::Float64
            | DataType::Decimal { .. }
            | DataType::Bool,
        ) => desc(ScalarCastPath::FromJson, CoercionContext::Explicit),
        _ => None,
    }
}

/// Casts a JSON scalar value to a fixed `DataType::Decimal { precision, scale }` target inside the
/// `types/` single type-dispatch point (`docs/internals/sql-and-types.md`).
pub(crate) fn cast_json_to_decimal(j: &Json, target: DataType) -> Result<Value> {
    let DataType::Decimal { precision, scale } = target else {
        unreachable!("cast_json_to_decimal requires DataType::Decimal");
    };
    match crate::json::json_to_scalar(j)? {
        Some(Value::Null) => Ok(Value::Null),
        Some(Value::Int64(n)) => Value::Int64(n)
            .coerce_to_type(target)
            .map_err(|_| crate::Error::NumericOverflow),
        Some(Value::Float64(f)) => {
            let text = f.get().to_string();
            Decimal::parse_rounded(&text, precision, scale).map(Value::Decimal)
        }
        Some(Value::Text(s)) => {
            Decimal::parse_rounded(s.trim(), precision, scale).map(Value::Decimal)
        }
        _ => Err(crate::Error::InvalidParameterValue {
            message: format!(
                "cannot cast json value {} to {}",
                j.as_str(),
                target.pg_type_name()
            ),
        }),
    }
}
