//! Shared identifiers, schema, values and errors for NexDB.

pub mod error;
pub mod ids;
pub mod range;
pub mod schema;
pub mod value;

pub use error::{ConflictTarget, Error, Result};
pub use ids::{
    CatalogVersion, ColumnId, PartitionId, RowId, Snapshot, SnapshotInterval, TableId, Timestamp,
    TxnId,
};
pub use range::KeyRange;
pub use schema::{ColumnDef, DataType, Row, TableDef, TableDefInput};
pub use value::{F64, Json, Value};
