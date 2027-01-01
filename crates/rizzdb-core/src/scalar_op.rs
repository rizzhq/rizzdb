//! Single-authority `#![no_std]` registry of built-in SQL scalar functions and operators
//! (`docs/internals/indexes-and-segments.md`, `docs/internals/sql-and-types.md`).
//!
//! Consolidates function identity, PostgreSQL 19 volatility classification (`IMMUTABLE` /
//! `STABLE` / `VOLATILE`), pure-infallible rewrite eligibility, and `eval_scalar` dispatch
//! membership into one exhaustive enum with zero `_ =>` wildcard arms in volatility analysis.

use crate::semantics::CastTarget;
use crate::types::DataType;

/// Static type of a scalar function or operator argument for volatility / immutability analysis.
///
/// Distinguishes an explicit SQL `NULL` literal (`ArgType::Null`) from an unresolved expression
/// type (`ArgType::Unknown`) so type-sensitive checks never silently accept `Unknown` as
/// `IMMUTABLE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArgType {
    /// Statically resolved concrete SQL [`DataType`].
    Known(DataType),
    /// Statically typed `NULL` literal.
    Null,
    /// Unresolved / unknown expression type (never treated as `IMMUTABLE` in type-sensitive rules).
    Unknown,
}

impl ArgType {
    /// Converts a legacy `Option<DataType>` where `None` is treated conservatively as `Unknown`.
    #[inline]
    #[must_use]
    pub const fn from_opt_conservative(dt: Option<DataType>) -> Self {
        match dt {
            Some(dt) => Self::Known(dt),
            None => Self::Unknown,
        }
    }

    /// Unwraps `Array(elem)` to its element [`DataType`], preserving `Null`/`Unknown` and
    /// non-array types unchanged.
    #[inline]
    #[must_use]
    pub const fn unwrap_array_elem(self) -> Self {
        match self {
            Self::Known(DataType::Array(elem)) => Self::Known(elem.to_data_type()),
            other => other,
        }
    }
}

/// PostgreSQL 19 function volatility class (`pg_proc.provolatile`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScalarVolatility {
    /// Result depends solely on argument values (`IMMUTABLE`). Permitted in ordered expression
    /// indexes and partial index predicates.
    Immutable,
    /// Deterministic within a single statement, but depends on session settings (`TimeZone`,
    /// `DateStyle`), statement clock, mutable `EnumDef` labels, or catalog metadata (`STABLE`).
    Stable,
    /// May return different values or mutate state across evaluations within a single statement
    /// (`VOLATILE`).
    Volatile,
}

/// Single-authority `#![no_std]` enum of all built-in SQL scalar functions and lowered operator
/// calls across `rizzdb-core`, `rizzdb-sql`, `rizzdb-funcs`, `rizzdb-log`, and `rizzdb-exec`.
///
/// Persisted inside [`crate::IndexExpr::Func`] as its canonical uppercase [`Self::as_str`] name
/// (100% byte-compatible with `CATALOG_KIND_VERSION_14`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BuiltinScalarOp {
    /// `ABS`
    Abs,
    /// `ARRAY_APPEND`
    ArrayAppend,
    /// `ARRAY_CAT`
    ArrayCat,
    /// `ARRAY_CONTAINED` (`<@`)
    ArrayContained,
    /// `ARRAY_CONTAINS` (`@>`)
    ArrayContains,
    /// `ARRAY_LENGTH`
    ArrayLength,
    /// `ARRAY_LOWER`
    ArrayLower,
    /// `ARRAY_NDIMS`
    ArrayNdims,
    /// `ARRAY_POSITION`
    ArrayPosition,
    /// `ARRAY_PREPEND`
    ArrayPrepend,
    /// `ARRAY_TO_STRING`
    ArrayToString,
    /// `ARRAY_UPPER`
    ArrayUpper,
    /// `ASCII`
    Ascii,
    /// `BIT_AND` (`&`)
    BitAnd,
    /// `BIT_NOT` (`~`)
    BitNot,
    /// `BIT_OR` (`|`)
    BitOr,
    /// `BIT_SHL` (`<<`)
    BitShl,
    /// `BIT_SHR` (`>>`)
    BitShr,
    /// `BIT_XOR` (`#`)
    BitXor,
    /// `BTRIM`
    Btrim,
    /// `CARDINALITY`
    Cardinality,
    /// `CEIL`
    Ceil,
    /// `CEILING`
    Ceiling,
    /// `CHARACTER_LENGTH`
    CharacterLength,
    /// `CHAR_LENGTH`
    CharLength,
    /// `CHR`
    Chr,
    /// `CLOCK_TIMESTAMP`
    ClockTimestamp,
    /// `COALESCE`
    Coalesce,
    /// `COL_DESCRIPTION`
    ColDescription,
    /// `CONCAT`
    Concat,
    /// `CONCAT_OP` (`||`)
    ConcatOp,
    /// `CONCAT_WS`
    ConcatWs,
    /// `CURRENT_DATABASE`
    CurrentDatabase,
    /// `CURRENT_DATE`
    CurrentDate,
    /// `CURRENT_SCHEMA`
    CurrentSchema,
    /// `CURRENT_SCHEMAS`
    CurrentSchemas,
    /// `CURRENT_SETTING`
    CurrentSetting,
    /// `CURRENT_TIMESTAMP`
    CurrentTimestamp,
    /// `CURRENT_USER`
    CurrentUser,
    /// `CURRVAL`
    Currval,
    /// `DATE_BIN`
    DateBin,
    /// `DATE_PART`
    DatePart,
    /// `DATE_TRUNC`
    DateTrunc,
    /// `DECODE`
    Decode,
    /// `ENCODE`
    Encode,
    /// `ENUM_FIRST`
    EnumFirst,
    /// `ENUM_LAST`
    EnumLast,
    /// `ENUM_RANGE`
    EnumRange,
    /// `ENUM_RANGE_ALL`
    EnumRangeAll,
    /// `EXP`
    Exp,
    /// `EXTRACT`
    Extract,
    /// `FLOOR`
    Floor,
    /// `FORMAT`
    Format,
    /// `FORMAT_TYPE`
    FormatType,
    /// `GEN_RANDOM_UUID`
    GenRandomUuid,
    /// `GREATEST`
    Greatest,
    /// `INITCAP`
    Initcap,
    /// `IS_DISTINCT_FROM`
    IsDistinctFrom,
    /// `IS_NOT_DISTINCT_FROM`
    IsNotDistinctFrom,
    /// `JSONB_ARRAY_LENGTH`
    JsonbArrayLength,
    /// `JSONB_BUILD_ARRAY`
    JsonbBuildArray,
    /// `JSONB_BUILD_OBJECT`
    JsonbBuildObject,
    /// `JSONB_CONCAT`
    JsonbConcat,
    /// `JSONB_CONTAINED`
    JsonbContained,
    /// `JSONB_CONTAINS`
    JsonbContains,
    /// `JSONB_DELETE`
    JsonbDelete,
    /// `JSONB_DELETE_ARRAY`
    JsonbDeleteArray,
    /// `JSONB_DELETE_IDX`
    JsonbDeleteIdx,
    /// `JSONB_DELETE_PATH`
    JsonbDeletePath,
    /// `JSONB_EXISTS`
    JsonbExists,
    /// `JSONB_EXISTS_ALL`
    JsonbExistsAll,
    /// `JSONB_EXISTS_ANY`
    JsonbExistsAny,
    /// `JSONB_EXTRACT_PATH`
    JsonbExtractPath,
    /// `JSONB_EXTRACT_PATH_TEXT`
    JsonbExtractPathText,
    /// `JSONB_PATH_EXTRACT`
    JsonbPathExtract,
    /// `JSONB_PATH_EXTRACT_TEXT`
    JsonbPathExtractText,
    /// `JSONB_SET`
    JsonbSet,
    /// `JSONB_STRIP_NULLS`
    JsonbStripNulls,
    /// `JSONB_TYPEOF`
    JsonbTypeof,
    /// `JSON_ARRAY_LENGTH`
    JsonArrayLength,
    /// `JSON_BOOL`
    JsonBool,
    /// `JSON_BUILD_ARRAY`
    JsonBuildArray,
    /// `JSON_BUILD_OBJECT`
    JsonBuildObject,
    /// `JSON_EXTRACT`
    JsonExtract,
    /// `JSON_EXTRACT_PATH`
    JsonExtractPath,
    /// `JSON_EXTRACT_PATH_TEXT`
    JsonExtractPathText,
    /// `JSON_FIELD`
    JsonField,
    /// `JSON_FIELD_TEXT`
    JsonFieldText,
    /// `JSON_FLOAT`
    JsonFloat,
    /// `JSON_INT`
    JsonInt,
    /// `JSON_STRIP_NULLS`
    JsonStripNulls,
    /// `JSON_TEXT`
    JsonText,
    /// `JSON_TYPEOF`
    JsonTypeof,
    /// `JUSTIFY_DAYS`
    JustifyDays,
    /// `JUSTIFY_HOURS`
    JustifyHours,
    /// `JUSTIFY_INTERVAL`
    JustifyInterval,
    /// `LASTVAL`
    Lastval,
    /// `LEAST`
    Least,
    /// `LEFT`
    Left,
    /// `LENGTH`
    Length,
    /// `LN`
    Ln,
    /// `LOWER`
    Lower,
    /// `LPAD`
    Lpad,
    /// `LTRIM`
    Ltrim,
    /// `MAKE_DATE`
    MakeDate,
    /// `MAKE_INTERVAL`
    MakeInterval,
    /// `MAKE_TIME`
    MakeTime,
    /// `MD5`
    Md5,
    /// `MOD`
    Mod,
    /// `NEXTVAL`
    Nextval,
    /// `NOW`
    Now,
    /// `NULLIF`
    Nullif,
    /// `OBJ_DESCRIPTION`
    ObjDescription,
    /// `OCTET_LENGTH`
    OctetLength,
    /// `PG_ANY_EQ`
    PgAnyEq,
    /// `PG_ARRAY`
    PgArray,
    /// `PG_ARRAY_INDEX`
    PgArrayIndex,
    /// `PG_ARRAY_SUBQUERY`
    PgArraySubquery,
    /// `PG_AT_TIME_ZONE`
    PgAtTimeZone,
    /// `PG_BACKEND_PID`
    PgBackendPid,
    /// `PG_BETWEEN`
    PgBetween,
    /// `PG_BETWEEN_SYMMETRIC`
    PgBetweenSymmetric,
    /// `PG_CMP_ALL_ARRAY`
    PgCmpAllArray,
    /// `PG_CMP_ALL_LIST`
    PgCmpAllList,
    /// `PG_CMP_ANY_ARRAY`
    PgCmpAnyArray,
    /// `PG_CMP_ANY_LIST`
    PgCmpAnyList,
    /// `PG_COLLATION_IS_VISIBLE`
    PgCollationIsVisible,
    /// `PG_ENCODING_TO_CHAR`
    PgEncodingToChar,
    /// `PG_GET_CONSTRAINTDEF`
    PgGetConstraintdef,
    /// `PG_GET_EXPR`
    PgGetExpr,
    /// `PG_GET_INDEXDEF`
    PgGetIndexdef,
    /// `PG_GET_SERIAL_SEQUENCE`
    PgGetSerialSequence,
    /// `PG_GET_STATISTICSOBJDEF_COLUMNS`
    PgGetStatisticsobjdefColumns,
    /// `PG_GET_TRIGGERDEF`
    PgGetTriggerdef,
    /// `PG_GET_USERBYID`
    PgGetUserbyid,
    /// `PG_GET_VIEWDEF`
    PgGetViewdef,
    /// `PG_ILIKE_ESCAPE`
    PgIlikeEscape,
    /// `PG_IN_LIST`
    PgInList,
    /// `PG_IS_FALSE`
    PgIsFalse,
    /// `PG_IS_NOT_FALSE`
    PgIsNotFalse,
    /// `PG_IS_NOT_TRUE`
    PgIsNotTrue,
    /// `PG_IS_NOT_UNKNOWN`
    PgIsNotUnknown,
    /// `PG_IS_TRUE`
    PgIsTrue,
    /// `PG_IS_UNKNOWN`
    PgIsUnknown,
    /// `PG_LIKE_ESCAPE`
    PgLikeEscape,
    /// `PG_PARTITION_ANCESTORS`
    PgPartitionAncestors,
    /// `PG_PARTITION_ROOT`
    PgPartitionRoot,
    /// `PG_REGCLASS`
    PgRegclass,
    /// `PG_REGEX_IMATCH`
    PgRegexImatch,
    /// `PG_REGEX_MATCH`
    PgRegexMatch,
    /// `PG_REGTYPE`
    PgRegtype,
    /// `PG_RELATION_IS_PUBLISHABLE`
    PgRelationIsPublishable,
    /// `PG_TABLE_IS_VISIBLE`
    PgTableIsVisible,
    /// `PG_TYPEOF`
    PgTypeof,
    /// `PG_TYPE_IS_VISIBLE`
    PgTypeIsVisible,
    /// `POSITION`
    Position,
    /// `POW`
    Pow,
    /// `POWER`
    Power,
    /// `QUOTE_IDENT`
    QuoteIdent,
    /// `RANDOM`
    Random,
    /// `REGEXP_MATCH`
    RegexpMatch,
    /// `REGEXP_REPLACE`
    RegexpReplace,
    /// `REPEAT`
    Repeat,
    /// `REPLACE`
    Replace,
    /// `REVERSE`
    Reverse,
    /// `RIGHT`
    Right,
    /// `ROUND`
    Round,
    /// `ROW_TO_JSON`
    RowToJson,
    /// `RPAD`
    Rpad,
    /// `RTRIM`
    Rtrim,
    /// `SESSION_USER`
    SessionUser,
    /// `SETVAL`
    Setval,
    /// `SPLIT_PART`
    SplitPart,
    /// `SQRT`
    Sqrt,
    /// `STRING_TO_ARRAY`
    StringToArray,
    /// `STRPOS`
    Strpos,
    /// `SUBSTR`
    Substr,
    /// `SUBSTRING`
    Substring,
    /// `TIMEOFDAY`
    Timeofday,
    /// `TO_CHAR`
    ToChar,
    /// `TO_DATE`
    ToDate,
    /// `TO_JSON`
    ToJson,
    /// `TO_JSONB`
    ToJsonb,
    /// `TO_REGCLASS`
    ToRegclass,
    /// `TO_REGNAMESPACE`
    ToRegnamespace,
    /// `TO_REGTYPE`
    ToRegtype,
    /// `TO_TIMESTAMP`
    ToTimestamp,
    /// `TRANSLATE`
    Translate,
    /// `TRIM`
    Trim,
    /// `UPPER`
    Upper,
    /// `VERSION`
    Version,
}

/// Canonical uppercase names of PostgreSQL-compatible `VOLATILE` functions whose value may change
/// across evaluations within a single query. Single source of truth shared across all crates.
pub const VOLATILE_FUNC_NAMES: &[&str] = &[
    "CLOCK_TIMESTAMP",
    "CURRVAL",
    "GEN_RANDOM_UUID",
    "LASTVAL",
    "NEXTVAL",
    "RANDOM",
    "SETVAL",
    "TIMEOFDAY",
];

impl BuiltinScalarOp {
    /// All built-in scalar operations sorted strictly by canonical uppercase [`Self::as_str`].
    pub const ALL: &'static [Self] = &[
        Self::Abs,
        Self::ArrayAppend,
        Self::ArrayCat,
        Self::ArrayContained,
        Self::ArrayContains,
        Self::ArrayLength,
        Self::ArrayLower,
        Self::ArrayNdims,
        Self::ArrayPosition,
        Self::ArrayPrepend,
        Self::ArrayToString,
        Self::ArrayUpper,
        Self::Ascii,
        Self::BitAnd,
        Self::BitNot,
        Self::BitOr,
        Self::BitShl,
        Self::BitShr,
        Self::BitXor,
        Self::Btrim,
        Self::Cardinality,
        Self::Ceil,
        Self::Ceiling,
        Self::CharacterLength,
        Self::CharLength,
        Self::Chr,
        Self::ClockTimestamp,
        Self::Coalesce,
        Self::ColDescription,
        Self::Concat,
        Self::ConcatOp,
        Self::ConcatWs,
        Self::CurrentDatabase,
        Self::CurrentDate,
        Self::CurrentSchema,
        Self::CurrentSchemas,
        Self::CurrentSetting,
        Self::CurrentTimestamp,
        Self::CurrentUser,
        Self::Currval,
        Self::DateBin,
        Self::DatePart,
        Self::DateTrunc,
        Self::Decode,
        Self::Encode,
        Self::EnumFirst,
        Self::EnumLast,
        Self::EnumRange,
        Self::EnumRangeAll,
        Self::Exp,
        Self::Extract,
        Self::Floor,
        Self::Format,
        Self::FormatType,
        Self::GenRandomUuid,
        Self::Greatest,
        Self::Initcap,
        Self::IsDistinctFrom,
        Self::IsNotDistinctFrom,
        Self::JsonbArrayLength,
        Self::JsonbBuildArray,
        Self::JsonbBuildObject,
        Self::JsonbConcat,
        Self::JsonbContained,
        Self::JsonbContains,
        Self::JsonbDelete,
        Self::JsonbDeleteArray,
        Self::JsonbDeleteIdx,
        Self::JsonbDeletePath,
        Self::JsonbExists,
        Self::JsonbExistsAll,
        Self::JsonbExistsAny,
        Self::JsonbExtractPath,
        Self::JsonbExtractPathText,
        Self::JsonbPathExtract,
        Self::JsonbPathExtractText,
        Self::JsonbSet,
        Self::JsonbStripNulls,
        Self::JsonbTypeof,
        Self::JsonArrayLength,
        Self::JsonBool,
        Self::JsonBuildArray,
        Self::JsonBuildObject,
        Self::JsonExtract,
        Self::JsonExtractPath,
        Self::JsonExtractPathText,
        Self::JsonField,
        Self::JsonFieldText,
        Self::JsonFloat,
        Self::JsonInt,
        Self::JsonStripNulls,
        Self::JsonText,
        Self::JsonTypeof,
        Self::JustifyDays,
        Self::JustifyHours,
        Self::JustifyInterval,
        Self::Lastval,
        Self::Least,
        Self::Left,
        Self::Length,
        Self::Ln,
        Self::Lower,
        Self::Lpad,
        Self::Ltrim,
        Self::MakeDate,
        Self::MakeInterval,
        Self::MakeTime,
        Self::Md5,
        Self::Mod,
        Self::Nextval,
        Self::Now,
        Self::Nullif,
        Self::ObjDescription,
        Self::OctetLength,
        Self::PgAnyEq,
        Self::PgArray,
        Self::PgArrayIndex,
        Self::PgArraySubquery,
        Self::PgAtTimeZone,
        Self::PgBackendPid,
        Self::PgBetween,
        Self::PgBetweenSymmetric,
        Self::PgCmpAllArray,
        Self::PgCmpAllList,
        Self::PgCmpAnyArray,
        Self::PgCmpAnyList,
        Self::PgCollationIsVisible,
        Self::PgEncodingToChar,
        Self::PgGetConstraintdef,
        Self::PgGetExpr,
        Self::PgGetIndexdef,
        Self::PgGetSerialSequence,
        Self::PgGetStatisticsobjdefColumns,
        Self::PgGetTriggerdef,
        Self::PgGetUserbyid,
        Self::PgGetViewdef,
        Self::PgIlikeEscape,
        Self::PgInList,
        Self::PgIsFalse,
        Self::PgIsNotFalse,
        Self::PgIsNotTrue,
        Self::PgIsNotUnknown,
        Self::PgIsTrue,
        Self::PgIsUnknown,
        Self::PgLikeEscape,
        Self::PgPartitionAncestors,
        Self::PgPartitionRoot,
        Self::PgRegclass,
        Self::PgRegexImatch,
        Self::PgRegexMatch,
        Self::PgRegtype,
        Self::PgRelationIsPublishable,
        Self::PgTableIsVisible,
        Self::PgTypeof,
        Self::PgTypeIsVisible,
        Self::Position,
        Self::Pow,
        Self::Power,
        Self::QuoteIdent,
        Self::Random,
        Self::RegexpMatch,
        Self::RegexpReplace,
        Self::Repeat,
        Self::Replace,
        Self::Reverse,
        Self::Right,
        Self::Round,
        Self::RowToJson,
        Self::Rpad,
        Self::Rtrim,
        Self::SessionUser,
        Self::Setval,
        Self::SplitPart,
        Self::Sqrt,
        Self::StringToArray,
        Self::Strpos,
        Self::Substr,
        Self::Substring,
        Self::Timeofday,
        Self::ToChar,
        Self::ToDate,
        Self::ToJson,
        Self::ToJsonb,
        Self::ToRegclass,
        Self::ToRegnamespace,
        Self::ToRegtype,
        Self::ToTimestamp,
        Self::Translate,
        Self::Trim,
        Self::Upper,
        Self::Version,
    ];

    /// Canonical uppercase SQL / WAL wire name (`CATALOG_KIND_VERSION_14` compatible).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Abs => "ABS",
            Self::ArrayAppend => "ARRAY_APPEND",
            Self::ArrayCat => "ARRAY_CAT",
            Self::ArrayContained => "ARRAY_CONTAINED",
            Self::ArrayContains => "ARRAY_CONTAINS",
            Self::ArrayLength => "ARRAY_LENGTH",
            Self::ArrayLower => "ARRAY_LOWER",
            Self::ArrayNdims => "ARRAY_NDIMS",
            Self::ArrayPosition => "ARRAY_POSITION",
            Self::ArrayPrepend => "ARRAY_PREPEND",
            Self::ArrayToString => "ARRAY_TO_STRING",
            Self::ArrayUpper => "ARRAY_UPPER",
            Self::Ascii => "ASCII",
            Self::BitAnd => "BIT_AND",
            Self::BitNot => "BIT_NOT",
            Self::BitOr => "BIT_OR",
            Self::BitShl => "BIT_SHL",
            Self::BitShr => "BIT_SHR",
            Self::BitXor => "BIT_XOR",
            Self::Btrim => "BTRIM",
            Self::Cardinality => "CARDINALITY",
            Self::Ceil => "CEIL",
            Self::Ceiling => "CEILING",
            Self::CharacterLength => "CHARACTER_LENGTH",
            Self::CharLength => "CHAR_LENGTH",
            Self::Chr => "CHR",
            Self::ClockTimestamp => "CLOCK_TIMESTAMP",
            Self::Coalesce => "COALESCE",
            Self::ColDescription => "COL_DESCRIPTION",
            Self::Concat => "CONCAT",
            Self::ConcatOp => "CONCAT_OP",
            Self::ConcatWs => "CONCAT_WS",
            Self::CurrentDatabase => "CURRENT_DATABASE",
            Self::CurrentDate => "CURRENT_DATE",
            Self::CurrentSchema => "CURRENT_SCHEMA",
            Self::CurrentSchemas => "CURRENT_SCHEMAS",
            Self::CurrentSetting => "CURRENT_SETTING",
            Self::CurrentTimestamp => "CURRENT_TIMESTAMP",
            Self::CurrentUser => "CURRENT_USER",
            Self::Currval => "CURRVAL",
            Self::DateBin => "DATE_BIN",
            Self::DatePart => "DATE_PART",
            Self::DateTrunc => "DATE_TRUNC",
            Self::Decode => "DECODE",
            Self::Encode => "ENCODE",
            Self::EnumFirst => "ENUM_FIRST",
            Self::EnumLast => "ENUM_LAST",
            Self::EnumRange => "ENUM_RANGE",
            Self::EnumRangeAll => "ENUM_RANGE_ALL",
            Self::Exp => "EXP",
            Self::Extract => "EXTRACT",
            Self::Floor => "FLOOR",
            Self::Format => "FORMAT",
            Self::FormatType => "FORMAT_TYPE",
            Self::GenRandomUuid => "GEN_RANDOM_UUID",
            Self::Greatest => "GREATEST",
            Self::Initcap => "INITCAP",
            Self::IsDistinctFrom => "IS_DISTINCT_FROM",
            Self::IsNotDistinctFrom => "IS_NOT_DISTINCT_FROM",
            Self::JsonbArrayLength => "JSONB_ARRAY_LENGTH",
            Self::JsonbBuildArray => "JSONB_BUILD_ARRAY",
            Self::JsonbBuildObject => "JSONB_BUILD_OBJECT",
            Self::JsonbConcat => "JSONB_CONCAT",
            Self::JsonbContained => "JSONB_CONTAINED",
            Self::JsonbContains => "JSONB_CONTAINS",
            Self::JsonbDelete => "JSONB_DELETE",
            Self::JsonbDeleteArray => "JSONB_DELETE_ARRAY",
            Self::JsonbDeleteIdx => "JSONB_DELETE_IDX",
            Self::JsonbDeletePath => "JSONB_DELETE_PATH",
            Self::JsonbExists => "JSONB_EXISTS",
            Self::JsonbExistsAll => "JSONB_EXISTS_ALL",
            Self::JsonbExistsAny => "JSONB_EXISTS_ANY",
            Self::JsonbExtractPath => "JSONB_EXTRACT_PATH",
            Self::JsonbExtractPathText => "JSONB_EXTRACT_PATH_TEXT",
            Self::JsonbPathExtract => "JSONB_PATH_EXTRACT",
            Self::JsonbPathExtractText => "JSONB_PATH_EXTRACT_TEXT",
            Self::JsonbSet => "JSONB_SET",
            Self::JsonbStripNulls => "JSONB_STRIP_NULLS",
            Self::JsonbTypeof => "JSONB_TYPEOF",
            Self::JsonArrayLength => "JSON_ARRAY_LENGTH",
            Self::JsonBool => "JSON_BOOL",
            Self::JsonBuildArray => "JSON_BUILD_ARRAY",
            Self::JsonBuildObject => "JSON_BUILD_OBJECT",
            Self::JsonExtract => "JSON_EXTRACT",
            Self::JsonExtractPath => "JSON_EXTRACT_PATH",
            Self::JsonExtractPathText => "JSON_EXTRACT_PATH_TEXT",
            Self::JsonField => "JSON_FIELD",
            Self::JsonFieldText => "JSON_FIELD_TEXT",
            Self::JsonFloat => "JSON_FLOAT",
            Self::JsonInt => "JSON_INT",
            Self::JsonStripNulls => "JSON_STRIP_NULLS",
            Self::JsonText => "JSON_TEXT",
            Self::JsonTypeof => "JSON_TYPEOF",
            Self::JustifyDays => "JUSTIFY_DAYS",
            Self::JustifyHours => "JUSTIFY_HOURS",
            Self::JustifyInterval => "JUSTIFY_INTERVAL",
            Self::Lastval => "LASTVAL",
            Self::Least => "LEAST",
            Self::Left => "LEFT",
            Self::Length => "LENGTH",
            Self::Ln => "LN",
            Self::Lower => "LOWER",
            Self::Lpad => "LPAD",
            Self::Ltrim => "LTRIM",
            Self::MakeDate => "MAKE_DATE",
            Self::MakeInterval => "MAKE_INTERVAL",
            Self::MakeTime => "MAKE_TIME",
            Self::Md5 => "MD5",
            Self::Mod => "MOD",
            Self::Nextval => "NEXTVAL",
            Self::Now => "NOW",
            Self::Nullif => "NULLIF",
            Self::ObjDescription => "OBJ_DESCRIPTION",
            Self::OctetLength => "OCTET_LENGTH",
            Self::PgAnyEq => "PG_ANY_EQ",
            Self::PgArray => "PG_ARRAY",
            Self::PgArrayIndex => "PG_ARRAY_INDEX",
            Self::PgArraySubquery => "PG_ARRAY_SUBQUERY",
            Self::PgAtTimeZone => "PG_AT_TIME_ZONE",
            Self::PgBackendPid => "PG_BACKEND_PID",
            Self::PgBetween => "PG_BETWEEN",
            Self::PgBetweenSymmetric => "PG_BETWEEN_SYMMETRIC",
            Self::PgCmpAllArray => "PG_CMP_ALL_ARRAY",
            Self::PgCmpAllList => "PG_CMP_ALL_LIST",
            Self::PgCmpAnyArray => "PG_CMP_ANY_ARRAY",
            Self::PgCmpAnyList => "PG_CMP_ANY_LIST",
            Self::PgCollationIsVisible => "PG_COLLATION_IS_VISIBLE",
            Self::PgEncodingToChar => "PG_ENCODING_TO_CHAR",
            Self::PgGetConstraintdef => "PG_GET_CONSTRAINTDEF",
            Self::PgGetExpr => "PG_GET_EXPR",
            Self::PgGetIndexdef => "PG_GET_INDEXDEF",
            Self::PgGetSerialSequence => "PG_GET_SERIAL_SEQUENCE",
            Self::PgGetStatisticsobjdefColumns => "PG_GET_STATISTICSOBJDEF_COLUMNS",
            Self::PgGetTriggerdef => "PG_GET_TRIGGERDEF",
            Self::PgGetUserbyid => "PG_GET_USERBYID",
            Self::PgGetViewdef => "PG_GET_VIEWDEF",
            Self::PgIlikeEscape => "PG_ILIKE_ESCAPE",
            Self::PgInList => "PG_IN_LIST",
            Self::PgIsFalse => "PG_IS_FALSE",
            Self::PgIsNotFalse => "PG_IS_NOT_FALSE",
            Self::PgIsNotTrue => "PG_IS_NOT_TRUE",
            Self::PgIsNotUnknown => "PG_IS_NOT_UNKNOWN",
            Self::PgIsTrue => "PG_IS_TRUE",
            Self::PgIsUnknown => "PG_IS_UNKNOWN",
            Self::PgLikeEscape => "PG_LIKE_ESCAPE",
            Self::PgPartitionAncestors => "PG_PARTITION_ANCESTORS",
            Self::PgPartitionRoot => "PG_PARTITION_ROOT",
            Self::PgRegclass => "PG_REGCLASS",
            Self::PgRegexImatch => "PG_REGEX_IMATCH",
            Self::PgRegexMatch => "PG_REGEX_MATCH",
            Self::PgRegtype => "PG_REGTYPE",
            Self::PgRelationIsPublishable => "PG_RELATION_IS_PUBLISHABLE",
            Self::PgTableIsVisible => "PG_TABLE_IS_VISIBLE",
            Self::PgTypeof => "PG_TYPEOF",
            Self::PgTypeIsVisible => "PG_TYPE_IS_VISIBLE",
            Self::Position => "POSITION",
            Self::Pow => "POW",
            Self::Power => "POWER",
            Self::QuoteIdent => "QUOTE_IDENT",
            Self::Random => "RANDOM",
            Self::RegexpMatch => "REGEXP_MATCH",
            Self::RegexpReplace => "REGEXP_REPLACE",
            Self::Repeat => "REPEAT",
            Self::Replace => "REPLACE",
            Self::Reverse => "REVERSE",
            Self::Right => "RIGHT",
            Self::Round => "ROUND",
            Self::RowToJson => "ROW_TO_JSON",
            Self::Rpad => "RPAD",
            Self::Rtrim => "RTRIM",
            Self::SessionUser => "SESSION_USER",
            Self::Setval => "SETVAL",
            Self::SplitPart => "SPLIT_PART",
            Self::Sqrt => "SQRT",
            Self::StringToArray => "STRING_TO_ARRAY",
            Self::Strpos => "STRPOS",
            Self::Substr => "SUBSTR",
            Self::Substring => "SUBSTRING",
            Self::Timeofday => "TIMEOFDAY",
            Self::ToChar => "TO_CHAR",
            Self::ToDate => "TO_DATE",
            Self::ToJson => "TO_JSON",
            Self::ToJsonb => "TO_JSONB",
            Self::ToRegclass => "TO_REGCLASS",
            Self::ToRegnamespace => "TO_REGNAMESPACE",
            Self::ToRegtype => "TO_REGTYPE",
            Self::ToTimestamp => "TO_TIMESTAMP",
            Self::Translate => "TRANSLATE",
            Self::Trim => "TRIM",
            Self::Upper => "UPPER",
            Self::Version => "VERSION",
        }
    }

    /// Parses a function name (ASCII case-insensitive) into a [`BuiltinScalarOp`] without
    /// allocating.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        let bytes = name.as_bytes();
        // Longest built-in name is `PG_GET_STATISTICSOBJDEF_COLUMNS` (31 bytes).
        if bytes.is_empty() || bytes.len() > 40 {
            return None;
        }
        let mut buf = [0u8; 40];
        for (dst, &b) in buf.iter_mut().zip(bytes.iter()) {
            *dst = b.to_ascii_uppercase();
        }
        let upper = core::str::from_utf8(&buf[..bytes.len()]).ok()?;
        let idx = Self::ALL
            .binary_search_by_key(&upper, |op| op.as_str())
            .ok()?;
        Some(Self::ALL[idx])
    }

    /// Whether this operation reads or mutates catalog/session metadata via the catalog function
    /// hook (`CATALOG_FUNCTIONS`).
    #[must_use]
    pub const fn is_catalog_func(self) -> bool {
        matches!(
            self,
            Self::ColDescription
                | Self::CurrentSchema
                | Self::CurrentSchemas
                | Self::Currval
                | Self::Lastval
                | Self::Nextval
                | Self::ObjDescription
                | Self::PgGetConstraintdef
                | Self::PgGetIndexdef
                | Self::PgGetSerialSequence
                | Self::PgGetViewdef
                | Self::PgPartitionAncestors
                | Self::PgRegclass
                | Self::PgRegtype
                | Self::PgTableIsVisible
                | Self::Setval
                | Self::ToRegclass
                | Self::ToRegnamespace
                | Self::ToRegtype
        )
    }

    /// Whether `rizzdb_funcs::eval_scalar` implements this operation directly (`COALESCE` is
    /// evaluated lazily by the expression tree evaluator; sequence/clock/catalog functions are
    /// handled by catalog/session hooks or reserved as volatile names).
    #[must_use]
    pub const fn is_eval_scalar(self) -> bool {
        !matches!(
            self,
            Self::Coalesce
                | Self::ClockTimestamp
                | Self::Currval
                | Self::Lastval
                | Self::Nextval
                | Self::PgGetConstraintdef
                | Self::PgGetIndexdef
                | Self::PgGetViewdef
                | Self::PgPartitionAncestors
                | Self::PgRegclass
                | Self::PgRegtype
                | Self::Random
                | Self::Setval
                | Self::Timeofday
                | Self::ToRegclass
                | Self::ToRegnamespace
                | Self::ToRegtype
        )
    }

    /// Whether this function is `VOLATILE` (may change value or mutate state within a query).
    #[must_use]
    pub const fn is_volatile(self) -> bool {
        matches!(
            self,
            Self::ClockTimestamp
                | Self::Currval
                | Self::GenRandomUuid
                | Self::Lastval
                | Self::Nextval
                | Self::Random
                | Self::Setval
                | Self::Timeofday
        )
    }

    /// Whether this operation is guaranteed pure (deterministic, side-effect free) and infallible
    /// for argument types `args` (assuming all argument subexpressions are pure and infallible).
    #[must_use]
    pub fn is_pure_infallible(self, args: &[ArgType]) -> bool {
        match self {
            Self::Coalesce => !args.is_empty(),
            Self::Nullif | Self::IsDistinctFrom | Self::IsNotDistinctFrom => {
                matches!(
                    args,
                    [ArgType::Known(a), ArgType::Known(b)]
                        if a == b && !matches!(a, DataType::Json | DataType::Array(_))
                )
            }
            Self::Length | Self::OctetLength => {
                matches!(args, [ArgType::Known(DataType::Text | DataType::Bytes)])
            }
            Self::CharLength | Self::CharacterLength => {
                matches!(args, [ArgType::Known(DataType::Text)])
            }
            Self::PgIsTrue
            | Self::PgIsNotTrue
            | Self::PgIsFalse
            | Self::PgIsNotFalse
            | Self::PgIsUnknown
            | Self::PgIsNotUnknown => {
                matches!(args, [ArgType::Known(DataType::Bool)])
            }
            Self::Abs
            | Self::ArrayAppend
            | Self::ArrayCat
            | Self::ArrayContained
            | Self::ArrayContains
            | Self::ArrayLength
            | Self::ArrayLower
            | Self::ArrayNdims
            | Self::ArrayPosition
            | Self::ArrayPrepend
            | Self::ArrayToString
            | Self::ArrayUpper
            | Self::Ascii
            | Self::BitAnd
            | Self::BitNot
            | Self::BitOr
            | Self::BitShl
            | Self::BitShr
            | Self::BitXor
            | Self::Btrim
            | Self::Cardinality
            | Self::Ceil
            | Self::Ceiling
            | Self::Chr
            | Self::ClockTimestamp
            | Self::ColDescription
            | Self::Concat
            | Self::ConcatOp
            | Self::ConcatWs
            | Self::CurrentDatabase
            | Self::CurrentDate
            | Self::CurrentSchema
            | Self::CurrentSchemas
            | Self::CurrentSetting
            | Self::CurrentTimestamp
            | Self::CurrentUser
            | Self::Currval
            | Self::DateBin
            | Self::DatePart
            | Self::DateTrunc
            | Self::Decode
            | Self::Encode
            | Self::EnumFirst
            | Self::EnumLast
            | Self::EnumRange
            | Self::EnumRangeAll
            | Self::Exp
            | Self::Extract
            | Self::Floor
            | Self::Format
            | Self::FormatType
            | Self::GenRandomUuid
            | Self::Greatest
            | Self::Initcap
            | Self::JsonbArrayLength
            | Self::JsonbBuildArray
            | Self::JsonbBuildObject
            | Self::JsonbConcat
            | Self::JsonbContained
            | Self::JsonbContains
            | Self::JsonbDelete
            | Self::JsonbDeleteArray
            | Self::JsonbDeleteIdx
            | Self::JsonbDeletePath
            | Self::JsonbExists
            | Self::JsonbExistsAll
            | Self::JsonbExistsAny
            | Self::JsonbExtractPath
            | Self::JsonbExtractPathText
            | Self::JsonbPathExtract
            | Self::JsonbPathExtractText
            | Self::JsonbSet
            | Self::JsonbStripNulls
            | Self::JsonbTypeof
            | Self::JsonArrayLength
            | Self::JsonBool
            | Self::JsonBuildArray
            | Self::JsonBuildObject
            | Self::JsonExtract
            | Self::JsonExtractPath
            | Self::JsonExtractPathText
            | Self::JsonField
            | Self::JsonFieldText
            | Self::JsonFloat
            | Self::JsonInt
            | Self::JsonStripNulls
            | Self::JsonText
            | Self::JsonTypeof
            | Self::JustifyDays
            | Self::JustifyHours
            | Self::JustifyInterval
            | Self::Lastval
            | Self::Least
            | Self::Left
            | Self::Ln
            | Self::Lower
            | Self::Lpad
            | Self::Ltrim
            | Self::MakeDate
            | Self::MakeInterval
            | Self::MakeTime
            | Self::Md5
            | Self::Mod
            | Self::Nextval
            | Self::Now
            | Self::ObjDescription
            | Self::PgAnyEq
            | Self::PgArray
            | Self::PgArrayIndex
            | Self::PgArraySubquery
            | Self::PgAtTimeZone
            | Self::PgBackendPid
            | Self::PgBetween
            | Self::PgBetweenSymmetric
            | Self::PgCmpAllArray
            | Self::PgCmpAllList
            | Self::PgCmpAnyArray
            | Self::PgCmpAnyList
            | Self::PgCollationIsVisible
            | Self::PgEncodingToChar
            | Self::PgGetConstraintdef
            | Self::PgGetExpr
            | Self::PgGetIndexdef
            | Self::PgGetSerialSequence
            | Self::PgGetStatisticsobjdefColumns
            | Self::PgGetTriggerdef
            | Self::PgGetUserbyid
            | Self::PgGetViewdef
            | Self::PgIlikeEscape
            | Self::PgInList
            | Self::PgLikeEscape
            | Self::PgPartitionAncestors
            | Self::PgPartitionRoot
            | Self::PgRegclass
            | Self::PgRegexImatch
            | Self::PgRegexMatch
            | Self::PgRegtype
            | Self::PgRelationIsPublishable
            | Self::PgTableIsVisible
            | Self::PgTypeof
            | Self::PgTypeIsVisible
            | Self::Position
            | Self::Pow
            | Self::Power
            | Self::QuoteIdent
            | Self::Random
            | Self::RegexpMatch
            | Self::RegexpReplace
            | Self::Repeat
            | Self::Replace
            | Self::Reverse
            | Self::Right
            | Self::Round
            | Self::RowToJson
            | Self::Rpad
            | Self::Rtrim
            | Self::SessionUser
            | Self::Setval
            | Self::SplitPart
            | Self::Sqrt
            | Self::StringToArray
            | Self::Strpos
            | Self::Substr
            | Self::Substring
            | Self::Timeofday
            | Self::ToChar
            | Self::ToDate
            | Self::ToJson
            | Self::ToJsonb
            | Self::ToRegclass
            | Self::ToRegnamespace
            | Self::ToRegtype
            | Self::ToTimestamp
            | Self::Translate
            | Self::Trim
            | Self::Upper
            | Self::Version => false,
        }
    }

    /// Exhaustive PostgreSQL 19 volatility classification for `self` given static argument types
    /// `args` and optional resolved `result_type`.
    ///
    /// Contains **zero `_ =>` wildcard arms**: adding any new [`BuiltinScalarOp`] forces an
    /// explicit compile-time volatility classification.
    #[must_use]
    pub fn volatility(self, args: &[ArgType], result_type: Option<DataType>) -> ScalarVolatility {
        let imm_if = |ok: bool| {
            if ok {
                ScalarVolatility::Immutable
            } else {
                ScalarVolatility::Stable
            }
        };
        match self {
            // --- Unconditionally VOLATILE ---
            Self::ClockTimestamp
            | Self::Currval
            | Self::GenRandomUuid
            | Self::Lastval
            | Self::Nextval
            | Self::Random
            | Self::Setval
            | Self::Timeofday => ScalarVolatility::Volatile,

            // --- Unconditionally STABLE (session clock, settings, catalog, enum/tz formatting) ---
            Self::ArrayToString
            | Self::ColDescription
            | Self::Concat
            | Self::ConcatWs
            | Self::CurrentDatabase
            | Self::CurrentDate
            | Self::CurrentSchema
            | Self::CurrentSchemas
            | Self::CurrentSetting
            | Self::CurrentTimestamp
            | Self::CurrentUser
            | Self::EnumFirst
            | Self::EnumLast
            | Self::EnumRange
            | Self::EnumRangeAll
            | Self::Format
            | Self::FormatType
            | Self::JsonbBuildArray
            | Self::JsonbBuildObject
            | Self::JsonBuildArray
            | Self::JsonBuildObject
            | Self::Now
            | Self::ObjDescription
            | Self::PgArraySubquery
            | Self::PgBackendPid
            | Self::PgCollationIsVisible
            | Self::PgEncodingToChar
            | Self::PgGetConstraintdef
            | Self::PgGetExpr
            | Self::PgGetIndexdef
            | Self::PgGetSerialSequence
            | Self::PgGetStatisticsobjdefColumns
            | Self::PgGetTriggerdef
            | Self::PgGetUserbyid
            | Self::PgGetViewdef
            | Self::PgPartitionAncestors
            | Self::PgPartitionRoot
            | Self::PgRegclass
            | Self::PgRegtype
            | Self::PgRelationIsPublishable
            | Self::PgTableIsVisible
            | Self::PgTypeof
            | Self::PgTypeIsVisible
            | Self::RowToJson
            | Self::SessionUser
            | Self::ToChar
            | Self::ToDate
            | Self::ToJson
            | Self::ToJsonb
            | Self::ToRegclass
            | Self::ToRegnamespace
            | Self::ToRegtype
            | Self::Version => ScalarVolatility::Stable,

            // --- Conditionally IMMUTABLE temporal operations ---
            Self::DateBin => imm_if(matches!(
                args,
                [_, ArgType::Known(src), ArgType::Known(origin)]
                    if src.is_immutable_date_bin_pair(*origin)
            )),
            Self::DateTrunc => imm_if(match args {
                [_, ArgType::Known(dt)] => dt.is_immutable_date_trunc_arg(),
                [_, ArgType::Known(DataType::Timestamptz), _] => true,
                _ => false,
            }),
            Self::DatePart | Self::Extract => imm_if(matches!(
                args,
                [_, ArgType::Known(dt)] if dt.is_immutable_extract_arg()
            )),
            Self::PgAtTimeZone => imm_if(matches!(
                args,
                [ArgType::Known(dt), _] if dt.is_immutable_at_time_zone_arg()
            )),
            Self::ToTimestamp => imm_if(matches!(
                args,
                [ArgType::Known(dt)] if dt.is_numeric()
            )),

            // --- Text formatting / identifier quoting with implicit conversion ---
            Self::ConcatOp => imm_if(
                args.len() == 2
                    && args.iter().all(|a| match a {
                        ArgType::Null => true,
                        ArgType::Known(dt) => !dt.is_non_immutable_text_format(),
                        ArgType::Unknown => false,
                    }),
            ),
            Self::QuoteIdent => imm_if(matches!(
                args,
                [ArgType::Null]
                    | [ArgType::Known(DataType::Text)]
                    | [ArgType::Known(_)]
                    if matches!(args, [ArgType::Null])
                        || matches!(args, [ArgType::Known(dt)] if dt.is_immutable_cast_to(DataType::Text))
            )),

            // --- Comparison-based operators (must reject TZ-dependent pairs and Unknown) ---
            Self::IsDistinctFrom | Self::IsNotDistinctFrom | Self::Nullif => imm_if(matches!(
                args,
                [a, b] if is_immutable_index_cmp(*a, *b)
            )),
            Self::Least | Self::Greatest => imm_if({
                let mut ok = !args.is_empty();
                let mut i = 0;
                while ok && i < args.len() {
                    if matches!(args[i], ArgType::Unknown) {
                        ok = false;
                        break;
                    }
                    let mut j = i + 1;
                    while j < args.len() {
                        if !is_immutable_index_cmp(args[i], args[j]) {
                            ok = false;
                            break;
                        }
                        j += 1;
                    }
                    i += 1;
                }
                ok
            }),
            Self::PgInList | Self::PgBetween | Self::PgBetweenSymmetric => {
                imm_if(args.split_first().is_some_and(|(lhs, rest)| {
                    !matches!(lhs, ArgType::Unknown)
                        && rest.iter().all(|r| is_immutable_index_cmp(*lhs, *r))
                }))
            }
            Self::PgAnyEq => imm_if(matches!(
                args,
                [lhs, rhs] if is_immutable_array_elem_cmp(*lhs, *rhs)
            )),
            Self::PgCmpAnyArray | Self::PgCmpAllArray => imm_if(matches!(
                args,
                [_, lhs, rhs] if is_immutable_array_elem_cmp(*lhs, *rhs)
            )),
            Self::PgCmpAnyList | Self::PgCmpAllList => imm_if(matches!(
                args,
                [_, lhs, rest @ ..]
                    if !matches!(lhs, ArgType::Unknown)
                        && rest.iter().all(|r| is_immutable_index_cmp(*lhs, *r))
            )),
            Self::ArrayContains | Self::ArrayContained => imm_if(matches!(
                args,
                [a, b]
                    if matches!(a, ArgType::Null | ArgType::Known(DataType::Array(_)))
                        && matches!(b, ArgType::Null | ArgType::Known(DataType::Array(_)))
                        && is_immutable_index_cmp(*a, *b)
            )),
            Self::ArrayPosition => imm_if(match args {
                [arr, needle] | [arr, needle, _] => is_immutable_array_elem_cmp(*needle, *arr),
                _ => false,
            }),

            // --- Array constructors, subscripts, and element-casting mutations ---
            Self::PgArray => imm_if(is_immutable_pg_array(args, result_type)),
            Self::PgArrayIndex => imm_if(match args {
                [
                    ArgType::Known(DataType::Text),
                    ArgType::Known(_) | ArgType::Null,
                ] => result_type.is_some_and(|dt| DataType::Text.is_immutable_cast_to(dt)),
                [
                    ArgType::Known(_) | ArgType::Null,
                    ArgType::Known(_) | ArgType::Null,
                ] => true,
                _ => false,
            }),
            Self::ArrayAppend => imm_if(match args {
                [ArgType::Known(DataType::Array(elem)), val] => {
                    is_immutable_arg_cast(*val, elem.to_data_type())
                }
                [ArgType::Null, ArgType::Known(_) | ArgType::Null] => true,
                _ => false,
            }),
            Self::ArrayPrepend => imm_if(match args {
                [val, ArgType::Known(DataType::Array(elem))] => {
                    is_immutable_arg_cast(*val, elem.to_data_type())
                }
                [ArgType::Known(_) | ArgType::Null, ArgType::Null] => true,
                _ => false,
            }),
            Self::ArrayCat => imm_if(match args {
                [
                    ArgType::Known(DataType::Array(la)),
                    ArgType::Known(DataType::Array(rb)),
                ] => {
                    let ldt = la.to_data_type();
                    let rdt = rb.to_data_type();
                    rdt.is_immutable_cast_to(ldt) && ldt.is_immutable_cast_to(rdt)
                }
                [
                    ArgType::Null,
                    ArgType::Known(DataType::Array(_)) | ArgType::Null,
                ]
                | [ArgType::Known(DataType::Array(_)), ArgType::Null]
                | [
                    ArgType::Known(DataType::Text),
                    ArgType::Known(DataType::Text),
                ] => true,
                _ => false,
            }),

            // --- Unconditionally IMMUTABLE pure scalar functions ---
            Self::Abs
            | Self::ArrayLength
            | Self::ArrayLower
            | Self::ArrayNdims
            | Self::ArrayUpper
            | Self::Ascii
            | Self::BitAnd
            | Self::BitNot
            | Self::BitOr
            | Self::BitShl
            | Self::BitShr
            | Self::BitXor
            | Self::Btrim
            | Self::Cardinality
            | Self::Ceil
            | Self::Ceiling
            | Self::CharacterLength
            | Self::CharLength
            | Self::Chr
            | Self::Coalesce
            | Self::Decode
            | Self::Encode
            | Self::Exp
            | Self::Floor
            | Self::Initcap
            | Self::JsonbArrayLength
            | Self::JsonbConcat
            | Self::JsonbContained
            | Self::JsonbContains
            | Self::JsonbDelete
            | Self::JsonbDeleteArray
            | Self::JsonbDeleteIdx
            | Self::JsonbDeletePath
            | Self::JsonbExists
            | Self::JsonbExistsAll
            | Self::JsonbExistsAny
            | Self::JsonbExtractPath
            | Self::JsonbExtractPathText
            | Self::JsonbPathExtract
            | Self::JsonbPathExtractText
            | Self::JsonbSet
            | Self::JsonbStripNulls
            | Self::JsonbTypeof
            | Self::JsonArrayLength
            | Self::JsonBool
            | Self::JsonExtract
            | Self::JsonExtractPath
            | Self::JsonExtractPathText
            | Self::JsonField
            | Self::JsonFieldText
            | Self::JsonFloat
            | Self::JsonInt
            | Self::JsonStripNulls
            | Self::JsonText
            | Self::JsonTypeof
            | Self::JustifyDays
            | Self::JustifyHours
            | Self::JustifyInterval
            | Self::Left
            | Self::Length
            | Self::Ln
            | Self::Lower
            | Self::Lpad
            | Self::Ltrim
            | Self::MakeDate
            | Self::MakeInterval
            | Self::MakeTime
            | Self::Md5
            | Self::Mod
            | Self::OctetLength
            | Self::PgIlikeEscape
            | Self::PgIsFalse
            | Self::PgIsNotFalse
            | Self::PgIsNotTrue
            | Self::PgIsNotUnknown
            | Self::PgIsTrue
            | Self::PgIsUnknown
            | Self::PgLikeEscape
            | Self::PgRegexImatch
            | Self::PgRegexMatch
            | Self::Position
            | Self::Pow
            | Self::Power
            | Self::RegexpMatch
            | Self::RegexpReplace
            | Self::Repeat
            | Self::Replace
            | Self::Reverse
            | Self::Right
            | Self::Round
            | Self::Rpad
            | Self::Rtrim
            | Self::SplitPart
            | Self::Sqrt
            | Self::StringToArray
            | Self::Strpos
            | Self::Substr
            | Self::Substring
            | Self::Translate
            | Self::Trim
            | Self::Upper => ScalarVolatility::Immutable,
        }
    }
}

/// Checks whether casting an argument of static type `arg` to `target` is `IMMUTABLE`.
fn is_immutable_arg_cast(arg: ArgType, target: DataType) -> bool {
    match arg {
        ArgType::Null => !matches!(target, DataType::Enum(_)),
        ArgType::Unknown => false,
        ArgType::Known(src) => src.is_immutable_cast_to(target),
    }
}

/// Checks whether comparing scalar `lhs` against elements of array expression `arr` is `IMMUTABLE`.
fn is_immutable_array_elem_cmp(lhs: ArgType, arr: ArgType) -> bool {
    match arr {
        ArgType::Null => !matches!(lhs, ArgType::Unknown),
        ArgType::Unknown => false,
        ArgType::Known(DataType::Array(elem)) => {
            is_immutable_index_cmp(lhs, ArgType::Known(elem.to_data_type()))
        }
        // Legacy text-encoded array literals parse elements via text input conversion.
        ArgType::Known(DataType::Text) => match lhs {
            ArgType::Null => true,
            ArgType::Unknown => false,
            ArgType::Known(dt) => DataType::Text.is_immutable_cast_to(dt),
        },
        ArgType::Known(other) => is_immutable_index_cmp(lhs, ArgType::Known(other)),
    }
}

/// Checks whether `ARRAY[args...]` with optional resolved `result_type` is `IMMUTABLE`.
fn is_immutable_pg_array(args: &[ArgType], result_type: Option<DataType>) -> bool {
    let target_elem = match result_type {
        Some(DataType::Array(e)) => Some(e.to_data_type()),
        _ => None,
    };
    for &arg in args {
        match arg {
            ArgType::Null => {}
            ArgType::Unknown => return false,
            ArgType::Known(src) => {
                if let Some(dst) = target_elem {
                    let src_elem = match src {
                        DataType::Array(inner) => inner.to_data_type(),
                        other => other,
                    };
                    if !src_elem.is_immutable_cast_to(dst) {
                        return false;
                    }
                }
            }
        }
    }
    if target_elem.is_none() {
        for (i, &a) in args.iter().enumerate() {
            for &b in &args[i + 1..] {
                if let (ArgType::Known(da), ArgType::Known(db)) = (a, b) {
                    let ea = match da {
                        DataType::Array(e) => e.to_data_type(),
                        other => other,
                    };
                    let eb = match db {
                        DataType::Array(e) => e.to_data_type(),
                        other => other,
                    };
                    if !ea.is_immutable_cast_to(eb) || !eb.is_immutable_cast_to(ea) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// Returns `true` if `name` (ASCII case-insensitive) is a PostgreSQL-compatible `VOLATILE`
/// function whose value may change across evaluations within the same query.
#[must_use]
pub fn is_volatile_func(name: &str) -> bool {
    BuiltinScalarOp::from_name(name).is_some_and(BuiltinScalarOp::is_volatile)
}

/// Single-authority PostgreSQL 19 `IMMUTABLE` check for scalar function/operator calls inside
/// index expressions and partial predicates (`docs/internals/indexes-and-segments.md`).
#[must_use]
pub fn is_immutable_index_func(
    op: BuiltinScalarOp,
    arg_types: &[ArgType],
    result_type: Option<DataType>,
) -> bool {
    op.volatility(arg_types, result_type) == ScalarVolatility::Immutable
}

/// Single-authority PostgreSQL 19 `IMMUTABLE` check for `CAST` inside index expressions and
/// partial predicates (`docs/internals/indexes-and-segments.md`).
///
/// Rejects `ArgType::Unknown`, casts that depend on session `TimeZone`, `DateStyle`, or mutable
/// `EnumDef` labels.
#[must_use]
pub fn is_immutable_index_cast(from: ArgType, target: &CastTarget) -> bool {
    if matches!(target, CastTarget::UnboundedNumeric) {
        return match from {
            ArgType::Null => true,
            ArgType::Unknown => false,
            ArgType::Known(dt) => dt.is_immutable_numeric_cast_source(),
        };
    }
    let target_dt = target.output_data_type();
    match from {
        ArgType::Null => !matches!(target_dt, DataType::Enum(_)),
        ArgType::Unknown => false,
        ArgType::Known(src) => src.is_immutable_cast_to(target_dt),
    }
}

/// Single-authority PostgreSQL 19 `IMMUTABLE` check for binary comparisons inside index
/// expressions and partial predicates (`docs/internals/indexes-and-segments.md`).
///
/// Rejects `ArgType::Unknown` and timezone-dependent `(Timestamptz, Date | Timestamp)` pairs.
#[must_use]
pub const fn is_immutable_index_cmp(lhs: ArgType, rhs: ArgType) -> bool {
    match (lhs, rhs) {
        (ArgType::Known(a), ArgType::Known(b)) => !a.is_tz_dependent_cmp_with(b),
        (ArgType::Null, ArgType::Known(_) | ArgType::Null) | (ArgType::Known(_), ArgType::Null) => {
            true
        }
        (ArgType::Unknown, _) | (_, ArgType::Unknown) => false,
    }
}

/// Single-authority PostgreSQL 19 `IMMUTABLE` check for binary arithmetic inside index
/// expressions and partial predicates (`docs/internals/indexes-and-segments.md`).
///
/// Rejects `ArgType::Unknown` and timezone-dependent `Timestamptz` arithmetic.
#[must_use]
pub const fn is_immutable_index_arith(lhs: ArgType, rhs: ArgType) -> bool {
    match (lhs, rhs) {
        (ArgType::Known(a), ArgType::Known(b)) => !a.is_tz_dependent_arith_with(b),
        (ArgType::Null, ArgType::Known(_) | ArgType::Null) | (ArgType::Known(_), ArgType::Null) => {
            true
        }
        (ArgType::Unknown, _) | (_, ArgType::Unknown) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EnumTypeId;
    use crate::types::ArrayElemType;

    #[test]
    fn all_ops_strictly_sorted_and_roundtrip_from_name() {
        for pair in BuiltinScalarOp::ALL.windows(2) {
            assert!(
                pair[0].as_str() < pair[1].as_str(),
                "BuiltinScalarOp::ALL must be strictly sorted by name: {:?} >= {:?}",
                pair[0].as_str(),
                pair[1].as_str()
            );
        }
        for &op in BuiltinScalarOp::ALL {
            assert_eq!(BuiltinScalarOp::from_name(op.as_str()), Some(op));
            assert_eq!(
                BuiltinScalarOp::from_name(&op.as_str().to_ascii_lowercase()),
                Some(op)
            );
        }
        let volatile_from_enum: alloc::vec::Vec<&str> = BuiltinScalarOp::ALL
            .iter()
            .copied()
            .filter(|op| op.is_volatile())
            .map(BuiltinScalarOp::as_str)
            .collect();
        assert_eq!(volatile_from_enum.as_slice(), VOLATILE_FUNC_NAMES);
    }

    #[test]
    fn volatility_rejects_unknown_quote_ident_enum_and_tz_array_append() {
        let mood = DataType::Enum(EnumTypeId::new(1));
        let tz_arr = DataType::Array(ArrayElemType::Timestamptz);
        assert_eq!(
            BuiltinScalarOp::QuoteIdent.volatility(&[ArgType::Known(mood)], None),
            ScalarVolatility::Stable
        );
        assert_eq!(
            BuiltinScalarOp::QuoteIdent.volatility(&[ArgType::Known(DataType::Timestamptz)], None),
            ScalarVolatility::Stable
        );
        assert_eq!(
            BuiltinScalarOp::QuoteIdent.volatility(&[ArgType::Unknown], None),
            ScalarVolatility::Stable
        );
        assert_eq!(
            BuiltinScalarOp::QuoteIdent.volatility(&[ArgType::Known(DataType::Text)], None),
            ScalarVolatility::Immutable
        );
        assert_eq!(
            BuiltinScalarOp::ArrayAppend.volatility(
                &[ArgType::Known(tz_arr), ArgType::Known(DataType::Text)],
                None
            ),
            ScalarVolatility::Stable
        );
        assert_eq!(
            BuiltinScalarOp::ArrayAppend.volatility(
                &[
                    ArgType::Known(tz_arr),
                    ArgType::Known(DataType::Timestamptz)
                ],
                None
            ),
            ScalarVolatility::Immutable
        );
        assert_eq!(
            BuiltinScalarOp::PgArray.volatility(
                &[
                    ArgType::Known(DataType::Text),
                    ArgType::Known(DataType::Timestamptz)
                ],
                Some(tz_arr)
            ),
            ScalarVolatility::Stable
        );
        assert!(!is_immutable_index_cmp(
            ArgType::Unknown,
            ArgType::Known(DataType::Int64)
        ));
        assert!(!is_immutable_index_arith(
            ArgType::Unknown,
            ArgType::Known(DataType::Int64)
        ));
    }
}
