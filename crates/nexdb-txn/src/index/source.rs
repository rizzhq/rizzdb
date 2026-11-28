//! How the index code reads a table's rows (Phase 29c, ADR 0041 decision 5): a narrow read
//! contract that the engine implements for its table reader. A type parameter with an
//! associated cursor type, so a settle or a build gains no dynamic dispatch and no allocation,
//! and reads at the same points and under the same locks as through the reader itself.

use nexdb_core::{Batch, ColumnId, Result, Row, RowId, TableDef, Timestamp};

/// The rows of one table, read at a snapshot (the engine's `TableReader`, narrowed).
pub trait RowSource {
    /// A chunked read of every row ([`RowSource::rows`]).
    type Chunks<'a>: RowChunks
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

    /// The given rows' columns as a batch (the reader's projected `multi_get`).
    ///
    /// # Errors
    ///
    /// As [`RowSource::row`]; `UnknownColumnName` for a column `def` does not have.
    #[allow(dead_code)] // Phase 29c: B13's facet algebra is its first caller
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
pub struct RowChunk {
    /// The chunk's rows, ascending by row id, with the timestamp of each visible version.
    pub rows: Vec<(RowId, Timestamp, Row)>,
    /// Rows may follow.
    pub more: bool,
}
