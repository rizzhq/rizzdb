//! Scalar SQL functions, string/math/JSON/array helpers, and pattern matching (`ADR-0062`).

use std::cmp::Ordering;

mod array;
mod bitwise;
pub mod catalog_eval;
mod core_str;
mod datetime_fmt;
mod enums;
pub mod expr_eval;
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
use rizzdb_core::{ArgType, BuiltinScalarOp, DataType, Error, Result, TimeZone, Value};

pub use self::array::format_pg_array_values;
#[doc(hidden)]
pub use self::array::{
    build_multidim_array, build_pg_array_values, eval_array_position, eval_array_subscript_text,
    infer_array_elem_type,
};
pub use self::expr_eval::{
    ScalarExprView, ScalarNode, cast_value, eval_row_compare_tree, eval_row_in_list_tree,
    eval_scalar_tree, expect_bool_condition,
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

/// Whether [`eval_scalar`] implements `name` (backed by single-authority [`BuiltinScalarOp`]).
#[must_use]
pub fn is_scalar(name: &str) -> bool {
    BuiltinScalarOp::from_name(name).is_some_and(BuiltinScalarOp::is_eval_scalar)
}

/// Returns `true` iff scalar function `name` with statically known argument types `arg_types`
/// is guaranteed pure and infallible (assuming all argument subexpressions are themselves pure
/// and infallible).
#[must_use]
pub fn is_pure_infallible_call(name: &str, arg_types: &[Option<DataType>]) -> bool {
    let Some(op) = BuiltinScalarOp::from_name(name) else {
        return false;
    };
    let typed: Vec<ArgType> = arg_types
        .iter()
        .map(|t| ArgType::from_opt_conservative(*t))
        .collect();
    op.is_pure_infallible(&typed)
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
