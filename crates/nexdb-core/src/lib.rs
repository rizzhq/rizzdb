//! Shared identifiers, schema, values and errors for NexDB.

pub mod error;
pub mod ids;

pub use error::{Error, Result};
pub use ids::{CatalogVersion, ColumnId, PartitionId, RowId, Snapshot, TableId, Timestamp, TxnId};
