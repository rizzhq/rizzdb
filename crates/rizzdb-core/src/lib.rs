//! Shared identifiers, schema, values, query AST and errors for RizzDB.

pub mod ast;
pub mod bands;
pub mod batch;
pub mod chunk;
pub mod ctx;
pub mod error;
pub mod hash;
pub mod ids;
pub mod json;
pub mod key;
pub mod like;
pub mod profile;
pub mod query_memory;
pub mod range;
pub mod result;
pub mod schema;
pub mod semantics;
pub mod types;
pub mod value;

pub use bands::{Bands, MAX_BAND_BOUNDS};
pub use batch::{Batch, Column, ColumnVec, Dict, ResultBatch, ValueRange};
pub use chunk::RowChunk;
pub use error::{ConflictTarget, Error, FormatKind, Result};
pub use ids::{
    CatalogVersion, ColumnId, IndexId, RowId, Snapshot, SnapshotInterval, TableId, Timestamp, TxnId,
};
pub use json::{
    JsonIndexEvent, JsonPathFilter, JsonPathProj, JsonScalarRef, MAX_JSON_FLATTEN_DEPTH,
    MAX_SHREDDED_PATH_LEN, MAX_SHREDDED_PATHS, ShreddedJson, ShreddedSubcolumn,
    coerce_shredded_scalar, json_extract_bool, json_extract_f64, json_extract_i64,
    json_extract_index_bool, json_extract_index_f64, json_extract_index_i64,
    json_extract_index_raw, json_extract_index_text, json_extract_normalized_path,
    json_extract_normalized_scalar, json_extract_normalized_typed, json_extract_path,
    json_extract_raw, json_extract_scalar, json_extract_text, json_extract_typed, json_field_raw,
    json_field_text, json_flatten_scalars, json_for_each_indexable, json_for_each_scalar,
    json_from_flat_object, json_scalar_value, reconstruct_json_row, shred_json_batch,
};
pub use key::{IndexColumn, Key, MAX_ENCODED_KEY_BYTES, check_encoded_key_len};
pub use like::{LikePattern, LikeToken, TextFilter};
pub use query_memory::{QueryMemoryHooks, ReadBudget};
pub use range::{IndexKeyRange, KeyRange};
pub use schema::{
    BitmapColumn, CheckConstraint, ColumnDef, ColumnTypeBound, Evolution, ForeignKeyAction,
    ForeignKeyConstraint, IndexDef, IndexKind, MAX_BITMAP_COLUMNS, MAX_CHAR_LEN, MAX_INDEX_COLUMNS,
    MAX_KEY_COLUMNS, MAX_VARCHAR_LEN, Row, SchemaChange, TableConstraints, TableDef, TableDefInput,
    TableStorage,
};
pub use semantics::{
    BinaryTypeCoercer, CastContext, CastRegistry, CastTarget, DEFAULT_MAX_CAST_STRING_BYTES,
    SqlSetKey, f64_rounding_i64_range, format_pg_array_element, i64_rounds_to_f64,
    parse_pg_array_elements, select_common_type, select_common_type_opt,
};
pub use types::{
    AvgAcc, DataType, Date, Decimal, NumericOp, Physical, PhysicalType, TimestampMicros, TypeKind,
};
pub use value::{F64, Json, Value};

/// Thread-local cooperative query cancellation callback signature.
#[doc(hidden)]
pub type QueryCancelHook = fn() -> Result<()>;

std::thread_local! {
    static QUERY_CANCEL_HOOK: std::cell::Cell<Option<QueryCancelHook>> =
        const { std::cell::Cell::new(None) };
}

/// Installs a thread-local cooperative query cancellation callback, returning the previous hook.
///
/// Called by `rizzdb-query`'s `with_query_control_hook` so lower layers (`LikePattern`, columnar
/// scans, row filters) can poll cancellation without introducing crate cycles or wall-clock calls.
#[doc(hidden)]
#[inline]
pub fn set_query_cancel_hook(hook: Option<QueryCancelHook>) -> Option<QueryCancelHook> {
    QUERY_CANCEL_HOOK.with(|slot| slot.replace(hook))
}

/// Polls the active thread-local query cancellation hook, if any (`Ok(())` outside query control).
#[inline]
pub fn check_query_cancel() -> Result<()> {
    match QUERY_CANCEL_HOOK.with(std::cell::Cell::get) {
        Some(hook) => hook(),
        None => Ok(()),
    }
}
