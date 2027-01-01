//! Scalar SQL functions, string/math/JSON/array helpers, and pattern matching (`ADR-0062`).

use std::cmp::Ordering;

mod array;
mod bitwise;
mod core_str;
mod datetime_fmt;
mod enums;
mod helpers;
pub mod index_eval;
mod json;
mod math_pg;
mod num_fmt;
mod regex;
mod regex_ext;
mod str_ext;
#[cfg(test)]
mod tests;

use rizzdb_core::ctx::{Reservation, Resources};
use rizzdb_core::{DataType, Error, Result, TimeZone, Value};

pub use self::array::format_pg_array_values;
#[doc(hidden)]
pub use self::array::{
    build_multidim_array, build_pg_array_values, eval_array_position, eval_array_subscript_text,
    infer_array_elem_type,
};
pub use self::helpers::format_pg_array_element;
#[doc(hidden)]
pub use self::helpers::parse_pg_array_metered;
pub use self::regex_ext::pg_regexp_matches;

#[inline(never)]
pub(crate) fn invalid(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: msg.into(),
    }
}

pub(crate) fn value_data_type(v: &Value) -> Option<DataType> {
    rizzdb_core::ast::BoundExpr::Literal(v.clone()).data_type()
}

/// Type-checked SQL comparison in `tz`: `NULL` is `Ok(None)`, incompatible types are an error,
/// decimals of different scales compare exactly, and `Date`/`Timestamp` promote to `Timestamptz`
/// using `tz` (docs/internals/sql-and-types.md).
pub(crate) fn safe_sql_cmp(a: &Value, b: &Value, tz: &TimeZone) -> Result<Option<Ordering>> {
    a.sql_cmp_mixed_in_tz(b, tz)
}

/// The scalar functions [`eval_scalar`] implements, sorted (`COALESCE`, which evaluates its
/// arguments lazily, is the evaluator's).
pub const SCALAR_FUNCTIONS: [&str; 174] = [
    "ABS",
    "ARRAY_APPEND",
    "ARRAY_CAT",
    "ARRAY_CONTAINED",
    "ARRAY_CONTAINS",
    "ARRAY_LENGTH",
    "ARRAY_LOWER",
    "ARRAY_NDIMS",
    "ARRAY_POSITION",
    "ARRAY_PREPEND",
    "ARRAY_TO_STRING",
    "ARRAY_UPPER",
    "ASCII",
    "BIT_AND",
    "BIT_NOT",
    "BIT_OR",
    "BIT_SHL",
    "BIT_SHR",
    "BIT_XOR",
    "BTRIM",
    "CARDINALITY",
    "CEIL",
    "CEILING",
    "CHARACTER_LENGTH",
    "CHAR_LENGTH",
    "CHR",
    "COL_DESCRIPTION",
    "CONCAT",
    "CONCAT_OP",
    "CONCAT_WS",
    "CURRENT_DATABASE",
    "CURRENT_DATE",
    "CURRENT_SCHEMA",
    "CURRENT_SCHEMAS",
    "CURRENT_SETTING",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "DATE_BIN",
    "DATE_PART",
    "DATE_TRUNC",
    "DECODE",
    "ENCODE",
    "ENUM_FIRST",
    "ENUM_LAST",
    "ENUM_RANGE",
    "ENUM_RANGE_ALL",
    "EXP",
    "EXTRACT",
    "FLOOR",
    "FORMAT",
    "FORMAT_TYPE",
    "GEN_RANDOM_UUID",
    "GREATEST",
    "INITCAP",
    "IS_DISTINCT_FROM",
    "IS_NOT_DISTINCT_FROM",
    "JSONB_ARRAY_LENGTH",
    "JSONB_BUILD_ARRAY",
    "JSONB_BUILD_OBJECT",
    "JSONB_CONCAT",
    "JSONB_CONTAINED",
    "JSONB_CONTAINS",
    "JSONB_DELETE",
    "JSONB_DELETE_ARRAY",
    "JSONB_DELETE_IDX",
    "JSONB_DELETE_PATH",
    "JSONB_EXISTS",
    "JSONB_EXISTS_ALL",
    "JSONB_EXISTS_ANY",
    "JSONB_EXTRACT_PATH",
    "JSONB_EXTRACT_PATH_TEXT",
    "JSONB_PATH_EXTRACT",
    "JSONB_PATH_EXTRACT_TEXT",
    "JSONB_SET",
    "JSONB_STRIP_NULLS",
    "JSONB_TYPEOF",
    "JSON_ARRAY_LENGTH",
    "JSON_BOOL",
    "JSON_BUILD_ARRAY",
    "JSON_BUILD_OBJECT",
    "JSON_EXTRACT",
    "JSON_EXTRACT_PATH",
    "JSON_EXTRACT_PATH_TEXT",
    "JSON_FIELD",
    "JSON_FIELD_TEXT",
    "JSON_FLOAT",
    "JSON_INT",
    "JSON_STRIP_NULLS",
    "JSON_TEXT",
    "JSON_TYPEOF",
    "JUSTIFY_DAYS",
    "JUSTIFY_HOURS",
    "JUSTIFY_INTERVAL",
    "LEAST",
    "LEFT",
    "LENGTH",
    "LN",
    "LOWER",
    "LPAD",
    "LTRIM",
    "MAKE_DATE",
    "MAKE_INTERVAL",
    "MAKE_TIME",
    "MD5",
    "MOD",
    "NOW",
    "NULLIF",
    "OBJ_DESCRIPTION",
    "OCTET_LENGTH",
    "PG_ANY_EQ",
    "PG_ARRAY",
    "PG_ARRAY_INDEX",
    "PG_ARRAY_SUBQUERY",
    "PG_AT_TIME_ZONE",
    "PG_BACKEND_PID",
    "PG_BETWEEN",
    "PG_BETWEEN_SYMMETRIC",
    "PG_CMP_ALL_ARRAY",
    "PG_CMP_ALL_LIST",
    "PG_CMP_ANY_ARRAY",
    "PG_CMP_ANY_LIST",
    "PG_COLLATION_IS_VISIBLE",
    "PG_ENCODING_TO_CHAR",
    "PG_GET_EXPR",
    "PG_GET_SERIAL_SEQUENCE",
    "PG_GET_STATISTICSOBJDEF_COLUMNS",
    "PG_GET_TRIGGERDEF",
    "PG_GET_USERBYID",
    "PG_ILIKE_ESCAPE",
    "PG_IN_LIST",
    "PG_IS_FALSE",
    "PG_IS_NOT_FALSE",
    "PG_IS_NOT_TRUE",
    "PG_IS_NOT_UNKNOWN",
    "PG_IS_TRUE",
    "PG_IS_UNKNOWN",
    "PG_LIKE_ESCAPE",
    "PG_PARTITION_ROOT",
    "PG_REGEX_IMATCH",
    "PG_REGEX_MATCH",
    "PG_RELATION_IS_PUBLISHABLE",
    "PG_TABLE_IS_VISIBLE",
    "PG_TYPEOF",
    "PG_TYPE_IS_VISIBLE",
    "POSITION",
    "POW",
    "POWER",
    "QUOTE_IDENT",
    "REGEXP_MATCH",
    "REGEXP_REPLACE",
    "REPEAT",
    "REPLACE",
    "REVERSE",
    "RIGHT",
    "ROUND",
    "ROW_TO_JSON",
    "RPAD",
    "RTRIM",
    "SESSION_USER",
    "SPLIT_PART",
    "SQRT",
    "STRING_TO_ARRAY",
    "STRPOS",
    "SUBSTR",
    "SUBSTRING",
    "TO_CHAR",
    "TO_DATE",
    "TO_JSON",
    "TO_JSONB",
    "TO_TIMESTAMP",
    "TRANSLATE",
    "TRIM",
    "UPPER",
    "VERSION",
];

/// Whether [`eval_scalar`] implements `name`.
#[must_use]
pub fn is_scalar(name: &str) -> bool {
    SCALAR_FUNCTIONS.binary_search(&name).is_ok()
}

/// Scalar functions that are pure (deterministic, side-effect free) and infallible under the
/// exact arity/type preconditions enforced by [`is_pure_infallible_call`].
///
/// Maintained directly beside [`SCALAR_FUNCTIONS`] so query rewrites (short-circuit guards and
/// uncorrelated `IN`-to-semi rewrites) share a single authority rather than maintaining separate
/// whitelists that can drift from [`eval_scalar`].
pub const PURE_INFALLIBLE_SCALARS: [&str; 14] = [
    "CHARACTER_LENGTH",
    "CHAR_LENGTH",
    "COALESCE",
    "IS_DISTINCT_FROM",
    "IS_NOT_DISTINCT_FROM",
    "LENGTH",
    "NULLIF",
    "OCTET_LENGTH",
    "PG_IS_FALSE",
    "PG_IS_NOT_FALSE",
    "PG_IS_NOT_TRUE",
    "PG_IS_NOT_UNKNOWN",
    "PG_IS_TRUE",
    "PG_IS_UNKNOWN",
];

/// Returns `true` iff scalar function `name` with statically known argument types `arg_types`
/// is guaranteed pure and infallible (assuming all argument subexpressions are themselves pure
/// and infallible).
#[must_use]
pub fn is_pure_infallible_call(name: &str, arg_types: &[Option<DataType>]) -> bool {
    let upper = name.to_ascii_uppercase();
    match upper.as_str() {
        "COALESCE" => !arg_types.is_empty(),
        "NULLIF" | "IS_DISTINCT_FROM" | "IS_NOT_DISTINCT_FROM" => {
            matches!(
                arg_types,
                [Some(a), Some(b)]
                    if a == b && !matches!(a, DataType::Json | DataType::Array(_))
            )
        }
        "LENGTH" | "OCTET_LENGTH" => {
            matches!(arg_types, [Some(DataType::Text | DataType::Bytes)])
        }
        "CHAR_LENGTH" | "CHARACTER_LENGTH" => {
            matches!(arg_types, [Some(DataType::Text)])
        }
        "PG_IS_TRUE" | "PG_IS_NOT_TRUE" | "PG_IS_FALSE" | "PG_IS_NOT_FALSE" | "PG_IS_UNKNOWN"
        | "PG_IS_NOT_UNKNOWN" => {
            matches!(arg_types, [Some(DataType::Bool)])
        }
        _ => false,
    }
}

/// The functions that read the system catalog: the old engine evaluates them itself, and the
/// new engine leaves a statement calling one uncovered until system tables are its scan
/// sources.
pub const CATALOG_FUNCTIONS: [&str; 19] = [
    "PG_GET_CONSTRAINTDEF",
    "PG_GET_INDEXDEF",
    "PG_GET_VIEWDEF",
    "PG_REGCLASS",
    "PG_REGTYPE",
    "TO_REGCLASS",
    "TO_REGNAMESPACE",
    "TO_REGTYPE",
    "PG_PARTITION_ANCESTORS",
    "CURRENT_SCHEMA",
    "CURRENT_SCHEMAS",
    "PG_TABLE_IS_VISIBLE",
    "PG_GET_SERIAL_SEQUENCE",
    "OBJ_DESCRIPTION",
    "COL_DESCRIPTION",
    "NEXTVAL",
    "CURRVAL",
    "SETVAL",
    "LASTVAL",
];

/// Evaluates the scalar function `name` on argument values: one implementation per function
/// for both engines. Memory, cancellation and the statement time come from `rc` (ADR-0080).
///
/// # Errors
///
/// The function's SQL error, `MemoryBudgetExceeded` or the cancel reason.
pub fn eval_scalar(name: &str, args: &[Value], rc: &dyn Resources) -> Result<Value> {
    if let Some(res) = core_str::try_eval(name, args, rc) {
        return res;
    }
    if let Some(res) = str_ext::try_eval(name, args, rc) {
        return res;
    }
    if let Some(res) = datetime_fmt::try_eval(name, args, rc) {
        return res;
    }
    if let Some(res) = regex_ext::try_eval(name, args, rc) {
        return res;
    }
    if let Some(res) = bitwise::try_eval(name, args) {
        return res;
    }
    if let Some(res) = json::try_eval(name, args, rc) {
        return res;
    }
    if let Some(res) = math_pg::try_eval(name, args, rc) {
        return res;
    }
    if let Some(res) = array::try_eval(name, args, rc) {
        return res;
    }
    if let Some(res) = enums::try_eval(name, args, rc) {
        return res;
    }
    match name {
        "STRING_AGG"
        | "STRING_AGG_DISTINCT"
        | "JSONB_AGG"
        | "JSON_AGG"
        | "JSONB_OBJECT_AGG"
        | "JSON_OBJECT_AGG" => Err(invalid(format!(
            "aggregate function {name} is not allowed in this clause"
        ))),
        _ => Err(Error::query_error(
            rizzdb_core::QueryErrorKind::UndefinedFunction,
            format!("unknown scalar function {name:?}"),
        )),
    }
}

/// Hard ceiling on a single dynamically constructed scalar string/array/JSON result.
pub const MAX_SCALAR_STRING_BYTES: usize = 16 * 1024 * 1024;

/// Checks cancellation, enforces both the active [`QueryMemoryPool`] and the per-value
/// hard ceiling before allocating a dynamically constructed scalar string/buffer, and returns
/// a guard that refunds transient bytes once the intermediate buffer is dropped.
pub(crate) fn reserve_scalar_bytes(rc: &dyn Resources, bytes: usize) -> Result<Reservation<'_>> {
    rc.check_cancel()?;
    let mut guard = Reservation::new(rc);
    guard.grow(bytes)?;
    if bytes > MAX_SCALAR_STRING_BYTES {
        return Err(Error::MemoryBudgetExceeded {
            used: bytes,
            budget: MAX_SCALAR_STRING_BYTES,
        });
    }
    Ok(guard)
}
