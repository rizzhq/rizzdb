//! Shared identifiers, schema, values, query AST and errors for RizzDB.

pub mod array;
pub mod array_val;
pub mod ast;
pub mod bands;
pub mod batch;
pub mod blob;
pub mod chunk;
pub mod ctx;
pub mod error;
pub mod guard;
pub mod hash;
pub mod ids;
pub mod json;
pub mod key;
pub mod like;
pub mod lock;
pub mod memory;
pub mod profile;
pub mod query_memory;
pub mod range;
pub mod result;
pub mod schema;
pub mod semantics;
pub mod types;
pub mod value;

pub use array_val::{ArrayIter, ArrayVal};
pub use bands::{Bands, MAX_BAND_BOUNDS};
pub use batch::{Batch, Column, ColumnVec, Dict, ResultBatch, ValueRange};
pub use blob::{
    BLOB_REF_LEN, BlobKind, BlobReader, BlobRef, BudgetedBlobReader,
    DEFAULT_INLINE_VALUE_THRESHOLD, MAX_VALUE_BYTES,
};
pub use chunk::RowChunk;
pub use error::{ConflictTarget, DecodeError, Error, FormatKind, Result};
pub use guard::{DEFAULT_RECURSION_DEPTH, DepthBudget, DropBomb};
pub use hash::{FxEntry, FxHasher, FxMap, FxSet};
pub use ids::{
    CatalogVersion, ColumnId, IndexId, RowId, Snapshot, SnapshotInterval, TableId, Timestamp, TxnId,
};
pub use json::{
    JsonIndexEvent, JsonPathFilter, JsonPathProj, JsonScalarRef, JsonTape, MAX_JSON_FLATTEN_DEPTH,
    MAX_JSON_NESTING_DEPTH, MAX_SHREDDED_PATH_LEN, MAX_SHREDDED_PATHS, RawJsonStr, ShreddedJson,
    ShreddedSubcolumn, TapeArrayIter, TapeNode, TapeObjectIter, TapeValue, coerce_shredded_scalar,
    json_extract_bool, json_extract_f64, json_extract_i64, json_extract_index_bool,
    json_extract_index_f64, json_extract_index_i64, json_extract_index_raw,
    json_extract_index_text, json_extract_normalized_scalar, json_extract_normalized_typed,
    json_extract_raw, json_extract_scalar, json_extract_text, json_extract_typed, json_field_raw,
    json_field_text, json_flatten_scalars, json_for_each_indexable, json_for_each_scalar,
    json_from_flat_object, json_to_scalar, normalize_json, reconstruct_json_row, shred_json_batch,
    validate_json,
};
pub use key::{IndexColumn, IndexDelta, Key, MAX_ENCODED_KEY_BYTES, check_encoded_key_len};
pub use like::{LikePattern, LikeToken, TextFilter};
pub use lock::{LockMode, LockOutcome, LockWait};
pub use memory::{
    AccountingAlloc, AccountingBuf, AccountingVec, ConsumerGuard, CountingAlloc, MemoryClass,
    MemoryGuard, MemoryManager, MemoryShares, MemorySlot, MemorySnapshot, ProcessAllocatedHook,
    QueryAllocPauseGuard, QueryAllocScope, QueryAllocSnapshot, QueryAllocStats, TrackedArc,
    TrackedBuf, TrackedHashMap, TrackedHashMapIntoIter, TrackedHashSet, TrackedHashSetIntoIter,
    TrackedString, TrackedVec,
};
pub use query_memory::ReadBudget;
pub use range::{IndexKeyRange, KeyRange};
pub use schema::{
    BitmapColumn, CheckConstraint, ColumnDef, ColumnTypeBound, Evolution, ForeignKeyAction,
    ForeignKeyConstraint, IdentityKind, IndexDef, IndexKind, MAX_BITMAP_COLUMNS, MAX_CHAR_LEN,
    MAX_INDEX_COLUMNS, MAX_KEY_COLUMNS, MAX_VARCHAR_LEN, Row, SchemaChange, SequenceDef,
    TableConstraints, TableDef, TableDefInput, TableStorage, ViewDef, ViewDep, make_schema_key,
    parse_qualified_ident, split_schema_name,
};
pub use semantics::{
    BinaryTypeCoercer, CastContext, CastRegistry, CastTarget, DEFAULT_MAX_CAST_STRING_BYTES,
    SqlSetKey, f64_rounding_i64_range, format_pg_array_element, i64_rounds_to_f64,
    parse_pg_array_elements, select_common_type, select_common_type_opt,
};
pub use types::{
    ArrayElemType, AvgAcc, CoercionContext, DataType, Date, Decimal, NumericOp, Physical,
    PhysicalType, TargetCmp, TimestampMicros, TypeKind,
};
pub use value::{F32, F64, Json, Value};
