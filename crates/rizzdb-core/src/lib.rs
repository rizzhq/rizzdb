//! Shared identifiers, schema, values and errors for RizzDB.

pub mod bands;
pub mod batch;
pub mod chunk;
pub mod error;
pub mod ids;
pub mod key;
pub mod like;
pub mod profile;
pub mod range;
pub mod result;
pub mod schema;
pub mod types;
pub mod value;

pub use bands::{Bands, MAX_BAND_BOUNDS};
pub use batch::{Batch, Column, ColumnVec, Dict, ResultBatch, ValueRange};
pub use chunk::RowChunk;
pub use error::{ConflictTarget, Error, FormatKind, Result};
pub use ids::{
    CatalogVersion, ColumnId, IndexId, RowId, Snapshot, SnapshotInterval, TableId, Timestamp, TxnId,
};
pub use key::{IndexColumn, Key};
pub use like::{LikePattern, LikeToken, TextFilter};
pub use range::{IndexKeyRange, KeyRange};
pub use schema::{
    BitmapColumn, ColumnDef, Evolution, IndexDef, IndexKind, MAX_BITMAP_COLUMNS, MAX_INDEX_COLUMNS,
    MAX_KEY_COLUMNS, Row, SchemaChange, TableDef, TableDefInput, TableStorage,
};
pub use types::{DataType, Date, Decimal, Physical, PhysicalType, TimestampMicros, TypeKind};
pub use value::{F64, Json, Value};
