//! How the index code reads a table's rows (ADR-0041 decision 5): a narrow read
//! contract that the engine implements for its table reader. A type parameter with an
//! associated cursor type, so a settle or a build gains no dynamic dispatch and no allocation,
//! and reads at the same points and under the same locks as through the reader itself.

use rizzdb_core::{Batch, ColumnId, Result, Row, RowId, TableDef, Timestamp};

/// The rows of one table, read at a snapshot (the engine's `TableReader`, narrowed).
pub trait RowSource {
    /// A chunked read of every row ([`RowSource::rows`]).
    type Chunks<'a>: RowChunks
    where
        Self: 'a;

    /// A chunked projected read of specific columns ([`RowSource::rows_projected`]).
    type BatchChunks<'a>: BatchChunks
    where
        Self: 'a;

    /// One row at `ts` (the table reader's `get`).
    ///
    /// # Errors
    ///
    /// A storage read failed.
    fn row(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>>;

    /// Every row at `ts`, in row-id order (the reader's full row scan).
    ///
    /// # Errors
    ///
    /// As [`RowSource::row`].
    fn rows(&self, ts: Timestamp) -> Result<Self::Chunks<'_>>;

    /// Projected columns of every visible row at `ts`, in row-id order (`Projection::Columns`).
    ///
    /// # Errors
    ///
    /// As [`RowSource::row`].
    fn rows_projected<'a>(
        &'a self,
        ts: Timestamp,
        def: &'a TableDef,
        columns: &'a [ColumnId],
    ) -> Result<Self::BatchChunks<'a>>;

    /// The given rows' columns as a batch (the reader's projected `multi_get`).
    ///
    /// # Errors
    ///
    /// As [`RowSource::row`]; `UnknownColumnName` for a column `def` does not have.
    fn columns(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        def: &TableDef,
        columns: &[ColumnId],
    ) -> Result<Batch>;
}

/// A chunked read of a [`RowSource`]'s rows.
pub trait RowChunks {
    /// The next rows, at most `max` row chains examined under one lock hold of the table.
    ///
    /// # Errors
    ///
    /// A storage read failed.
    fn next_rows(&mut self, max: usize) -> Result<RowChunk>;
}

/// One chunk of [`RowChunks::next_rows`].
#[derive(Debug)]
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct RowChunk {
    /// The chunk's rows, ascending by row id, with the timestamp of each visible version.
    pub rows: Vec<(RowId, Timestamp, Row)>,
    /// Rows may follow.
    pub more: bool,
}

/// A chunked projected read of a [`RowSource`]'s columns.
pub trait BatchChunks {
    /// The next batch of projected columns, at most `max` row chains examined per step.
    ///
    /// # Errors
    ///
    /// A storage read failed.
    fn next_batch(&mut self, max: usize) -> Result<BatchChunk>;
}

/// One chunk of [`BatchChunks::next_batch`].
#[derive(Debug)]
pub struct BatchChunk {
    /// Projected columns of visible rows, ascending by row id.
    pub batch: Batch,
    /// Rows may follow.
    pub more: bool,
}
