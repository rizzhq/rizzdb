//! Shared identifiers, schema, values and errors for NexDB.

pub mod error;
pub mod ids;
pub mod schema;
pub mod value;

pub use error::{ConflictTarget, Error, Result};
pub use ids::{CatalogVersion, ColumnId, PartitionId, RowId, Snapshot, TableId, Timestamp, TxnId};
pub use schema::{ColumnDef, DataType, Row, TableDef, TableDefInput};
pub use value::{F64, Json, Value};
