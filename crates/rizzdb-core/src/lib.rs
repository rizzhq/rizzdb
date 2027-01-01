//! Shared identifiers, schema, values, query AST and errors for RizzDB.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

#[cfg(not(feature = "std"))]
pub(crate) mod alloc_prelude {
    pub use alloc::borrow::ToOwned;
    pub use alloc::boxed::Box;
    pub use alloc::string::{String, ToString};
    pub use alloc::vec::Vec;
    pub use alloc::{format, vec};
}

/// Pure IEEE-754 `f64` rounding/power helpers available in both `std` and `#![no_std]` builds.
pub(crate) mod f64_math {
    #[inline]
    pub(crate) fn trunc(x: f64) -> f64 {
        #[cfg(feature = "std")]
        {
            x.trunc()
        }
        #[cfg(not(feature = "std"))]
        {
            let bits = x.to_bits();
            let sign = bits & (1u64 << 63);
            let exp_bits = ((bits >> 52) & 0x7ff) as i32;
            let exp = exp_bits - 1023;
            if exp < 0 {
                return f64::from_bits(sign);
            }
            if exp >= 52 {
                return x;
            }
            let frac_mask = (1u64 << (52 - exp)) - 1;
            f64::from_bits(bits & !frac_mask)
        }
    }

    #[inline]
    pub(crate) fn fract(x: f64) -> f64 {
        #[cfg(feature = "std")]
        {
            x.fract()
        }
        #[cfg(not(feature = "std"))]
        {
            x - trunc(x)
        }
    }

    #[inline]
    pub(crate) fn floor(x: f64) -> f64 {
        #[cfg(feature = "std")]
        {
            x.floor()
        }
        #[cfg(not(feature = "std"))]
        {
            let t = trunc(x);
            if x < t { t - 1.0 } else { t }
        }
    }

    #[inline]
    pub(crate) fn ceil(x: f64) -> f64 {
        #[cfg(feature = "std")]
        {
            x.ceil()
        }
        #[cfg(not(feature = "std"))]
        {
            let t = trunc(x);
            if x > t { t + 1.0 } else { t }
        }
    }

    #[inline]
    pub(crate) fn round_ties_even(x: f64) -> f64 {
        #[cfg(feature = "std")]
        {
            x.round_ties_even()
        }
        #[cfg(not(feature = "std"))]
        {
            const TWO_52: f64 = 4_503_599_627_370_496.0;
            if !x.is_finite() || x.abs() >= TWO_52 {
                return x;
            }
            let magic = TWO_52.copysign(x);
            ((x + magic) - magic).copysign(x)
        }
    }

    #[inline]
    pub(crate) fn pow10_i32(exp: i32) -> f64 {
        #[cfg(feature = "std")]
        {
            10_f64.powi(exp)
        }
        #[cfg(not(feature = "std"))]
        {
            let mut base = 10.0_f64;
            let mut n = exp.unsigned_abs();
            let mut acc = 1.0_f64;
            while n > 0 {
                if (n & 1) != 0 {
                    acc *= base;
                }
                n >>= 1;
                if n > 0 {
                    base *= base;
                }
            }
            if exp < 0 { 1.0 / acc } else { acc }
        }
    }
}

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
mod open_table;
#[cfg(feature = "std")]
pub mod profile;
pub mod query_memory;
pub mod range;
pub mod result;
pub mod scalar_op;
pub mod schema;
pub mod semantics;
pub mod sql_ident;
pub mod types;
pub mod value;
#[cfg(kani)]
mod verify_kani;

pub use array_val::{ArrayIter, ArrayVal};
pub use bands::{Bands, MAX_BAND_BOUNDS};
pub use batch::{Batch, Column, ColumnTypeMismatch, ColumnVec, Dict, ResultBatch, ValueRange};
pub use blob::{
    BLOB_REF_LEN, BlobKind, BlobReader, BlobRef, BudgetedBlobReader,
    DEFAULT_INLINE_VALUE_THRESHOLD, MAX_VALUE_BYTES,
};
pub use chunk::RowChunk;
pub use error::{
    CancelKind, CharTypeKind, CheckpointCorruptedError, ConflictTarget, ConstraintViolation,
    CorruptedFileError, DecodeError, Error, ErrorRecoveryClass, FormatKind, IoError,
    NotCoveredError, PowerErrorKind, QueryErrorKind, Result, SchemaErrorKind,
    UnsupportedFormatError, WriteStalledError,
};
pub use guard::{DEFAULT_RECURSION_DEPTH, DepthBudget, DropBomb};
pub use hash::{
    FoldHash, FoldHasher, FoldMap, FoldSet, FxEntry, FxHasher, FxMap, FxSet, SipHash13,
    SipHasher13, SipMap, TableHash, derive_stmt_seed, fold_hash_one, fold_seed_pair, folded_mul,
    sip_hash_13, sip_hash_one,
};
pub use ids::{
    CatalogVersion, ColumnId, EnumTypeId, IndexId, RowId, SequenceId, Snapshot, SnapshotInterval,
    TableId, Timestamp, TxnId,
};
pub use json::{
    JsonIndexEvent, JsonPathFilter, JsonPathProj, JsonScalarRef, JsonTape, JsonbMcv,
    JsonbPathRecord, JsonbPathStats, JsonbPathStatsBuilder, MAX_JSON_FLATTEN_DEPTH,
    MAX_JSON_NESTING_DEPTH, MAX_SHREDDED_PATH_LEN, MAX_SHREDDED_PATHS, RawJsonStr, ShreddedJson,
    ShreddedSubcolumn, TapeArrayIter, TapeNode, TapeObjectIter, TapeValue, coerce_shredded_scalar,
    json_extract_bool, json_extract_f64, json_extract_i64, json_extract_index_bool,
    json_extract_index_f64, json_extract_index_i64, json_extract_index_raw,
    json_extract_index_text, json_extract_normalized_scalar, json_extract_normalized_typed,
    json_extract_raw, json_extract_scalar, json_extract_text, json_extract_typed, json_field_raw,
    json_field_text, json_flatten_scalars, json_for_each_indexable, json_for_each_scalar,
    json_from_flat_object, json_to_scalar, normalize_json, normalize_json_tracked,
    reconstruct_json_row, reconstruct_json_row_tracked, shred_json_batch, shred_json_batch_tracked,
    validate_json,
};
pub use key::{IndexColumn, IndexDelta, Key, MAX_ENCODED_KEY_BYTES, check_encoded_key_len};
pub use like::{LikePattern, LikeToken, TextFilter};
pub use lock::{LockMode, LockOutcome, LockWait};
pub use memory::{
    AccountingAlloc, AccountingBuf, AccountingVec, ArbitratorAccounting, ArbitratorSnapshot,
    ConsumerGuard, DEFAULT_RELEASE_DELAY_NANOS, DEFAULT_SLAB_BYTES, ExternalUsage, HysteresisState,
    MAX_SLAB_SLOTS, MemoryClass, MemoryGuard, MemoryManager, MemoryShares, MemorySlot,
    MemorySnapshot, NUM_SIZE_CLASSES, OutOfMemory, SIZE_CLASS_BYTES, SLAB_NONE_IDX, Slab,
    SlabOwner, SlabSlice, SlabSlotBitmap, TrackedArc, TrackedBuf, TrackedHashMap, TrackedHashSet,
    TrackedString, TrackedVec, default_cache_ceiling, default_work_reserve, size_class_for,
};
#[cfg(feature = "std")]
pub use memory::{
    AllocatedBytesFn, CountingAlloc, DEFAULT_DRIFT_THRESHOLD_BYTES, DriftSnapshot,
    MemoryArbitrator, MemoryDriftTracker, MonotonicNanosHook, PressureGuard, ProcessAllocatedHook,
    QueryAllocPauseGuard, QueryAllocScope, QueryAllocSnapshot, QueryAllocStats, WorkSlab,
};
pub use query_memory::ReadBudget;
pub use range::{IndexKeyRange, KeyRange};
pub use scalar_op::{
    ArgType, BuiltinScalarOp, ScalarVolatility, VOLATILE_FUNC_NAMES, is_immutable_index_arith,
    is_immutable_index_cast, is_immutable_index_cmp, is_immutable_index_func, is_volatile_func,
};
pub use schema::{
    BitmapColumn, CatalogDeparseCtx, CatalogExpr, CheckConstraint, ColumnDef, ColumnTypeBound,
    CommentTarget, ENUM_SORT_STEP, EnumDef, EnumLabel, EnumPlacement, Evolution, ExprContext,
    ForeignKeyAction, ForeignKeyConstraint, IdentityKind, IndexArithOp, IndexDef, IndexExpr,
    IndexKey, IndexKind, MAX_BITMAP_COLUMNS, MAX_CATALOG_EXPR_DEPTH, MAX_CATALOG_EXPR_NODES,
    MAX_CHAR_LEN, MAX_COMMENT_BYTES, MAX_CONSTRAINT_EXPR_BYTES, MAX_ENUM_LABEL_BYTES,
    MAX_ENUM_LABELS, MAX_INDEX_COLUMNS, MAX_INDEX_EXPR_DEPTH, MAX_INDEX_EXPR_NODES,
    MAX_KEY_COLUMNS, MAX_TABLE_CONSTRAINT_EXPR_BYTES, MAX_VARCHAR_LEN, ObjectName,
    ParsedObjectName, Row, SchemaChange, SchemaConflictContract, SequenceDef, TableConstraints,
    TableDef, TableDefInput, TableStorage, ViewDef, ViewDep, validate_comment_text,
};
pub use semantics::{
    BinaryTypeCoercer, CastContext, CastDescriptor, CastRegistry, CastTarget,
    DEFAULT_MAX_CAST_STRING_BYTES, ScalarCastPath, SqlSetKey, f64_rounding_i64_range,
    format_pg_array_element, i64_rounds_to_f64, lookup_scalar_cast, parse_pg_array_elements,
    select_common_type, select_common_type_opt,
};
pub use sql_ident::{
    is_reserved_column_alias, is_reserved_sql_ident, is_reserved_table_alias,
    quote_qualified_ident, quote_qualified_ident_if_needed, quote_sql_ident,
    quote_sql_ident_if_needed, quoted_sql_ident_len, sql_ident_needs_quoting,
};
pub use types::{
    ArrayElemType, AvgAcc, CoercionContext, DataType, Date, Decimal, ENUM_OID_BASE, Interval,
    IntervalFields, MAX_PG_TZ_OFFSET_SECS, NumericOp, Physical, PhysicalType, TargetCmp,
    TimeMicros, TimeZone, TimestampMicros, TypeKind, make_date,
};
pub use value::{EnumVal, F32, F64, Json, Value};
