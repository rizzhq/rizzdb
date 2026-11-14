//! Shared identifiers, schema, values and errors for NexDB.

pub mod batch;
pub mod chunk;
pub mod error;
pub mod ids;
pub mod query;
pub mod range;
pub mod schema;
pub mod value;

pub use batch::{Batch, Column, ColumnVec, Dict, ResultBatch, ValueRange};
pub use chunk::RowChunk;
pub use error::{ConflictTarget, Error, Result};
pub use ids::{
    CatalogVersion, ColumnId, IndexId, PartitionId, ProjectionId, RowId, Snapshot,
    SnapshotInterval, TableId, Timestamp, TxnId,
};
pub use range::KeyRange;
pub use schema::{
    ColumnDef, DataType, Evolution, IndexDef, ProjectionDef, Row, SchemaChange, TableDef,
    TableDefInput, TableStorage,
};
pub use value::{F64, Json, Value};
