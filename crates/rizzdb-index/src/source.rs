//! How the index code reads a table's rows (ADR-0041 decision 5): a narrow read
//! contract that the engine implements for its table reader.

use rizzdb_core::{Batch, ColumnId, Result, RowId, TableDef, Timestamp};

/// Projected column reads of one table at a snapshot (the engine's `TableReader`, narrowed).
pub trait RowSource {
    /// The given rows' columns as a batch (the reader's projected `multi_get`).
    ///
    /// # Errors
    ///
    /// A storage read failed; `UnknownColumnName` for a column `def` does not have.
    fn columns(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        def: &TableDef,
        columns: &[ColumnId],
    ) -> Result<Batch>;
}
