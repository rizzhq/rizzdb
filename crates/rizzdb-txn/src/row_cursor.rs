//! Row cursors: the rows of a primary-key or ordered-index range at a transaction's snapshot,
//! with the write-set overlay, pulled as bounded batches in `RowId` order (ADR-0067).
//!
//! Opening a cursor reads the range's entries (the key or index tree, with the transaction's
//! own entries merged in) and keeps only each entry's `RowId` and own row image, sorted by
//! `RowId`, charged to the query memory pool while the cursor lives. Each
//! [`RowCursor::next_batch`] polls cancellation and fetches the committed rows of the next
//! entries (a projected `multi_get` under the read guard), merges the own images among them,
//! and returns that batch. A batch has at most `stream_batch_rows` rows and, once the rows'
//! width is known from the batches before, about [`BATCH_BYTES`]. So a range of any size is
//! read with one bounded batch held at a time, and stops at the next batch when the query is
//! cancelled.

use rizzdb_core::{Batch, Column, ColumnId, ReadBudget, Result, Row, RowId, TableDef, TableId};

use crate::txn::Txn;

/// About the bytes of one batch: the rows of the next batch are as many as fit at the width
/// of the rows read so far (the first batch takes [`FIRST_BATCH_ROWS`]).
const BATCH_BYTES: usize = 256 * 1024;

/// The rows of a cursor's first batch, before any row's width is known.
const FIRST_BATCH_ROWS: usize = 256;

/// The rows of a range as bounded batches in `RowId` order ([`Txn::scan_range_cursor`],
/// [`Txn::index_ranges_cursor`]). An iterator of batches; after an error it ends.
pub struct RowCursor<'t> {
    txn: &'t Txn<'t>,
    table: TableId,
    def: TableDef,
    columns: Vec<ColumnId>,
    /// The entries' rows: `None` for a committed row still to fetch, the image of an own one.
    entries: Vec<(RowId, Option<Row>)>,
    pos: usize,
    /// The rows of the next batch.
    next_rows: usize,
    failed: bool,
    /// Holds the entries' bytes in the query memory pool while the cursor lives.
    _budget: ReadBudget,
}

impl<'t> RowCursor<'t> {
    /// A cursor over `entries` (a range's overlaid entries: each row's id and own image, in any
    /// order) of `table`; the entries are charged to the query memory pool while it lives.
    pub(crate) fn open(
        txn: &'t Txn<'t>,
        table: TableId,
        def: TableDef,
        columns: &[ColumnId],
        mut entries: Vec<(RowId, Option<Row>)>,
    ) -> Result<Self> {
        let mut budget = ReadBudget::new();
        budget.grow(
            entries
                .iter()
                .map(|(_, own)| {
                    16 + own
                        .as_ref()
                        .map_or(0, rizzdb_core::query_memory::row_entry_bytes)
                })
                .sum(),
        )?;
        entries.sort_unstable_by_key(|(id, _)| *id);
        let max_rows = txn.engine.stream_batch_rows();
        Ok(Self {
            txn,
            table,
            def,
            columns: columns.to_vec(),
            entries,
            pos: 0,
            next_rows: max_rows.min(FIRST_BATCH_ROWS),
            failed: false,
            _budget: budget,
        })
    }

    /// How many rows the cursor returns in all.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the range has no row.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The next batch of at most `stream_batch_rows` rows (none past the last), projected to
    /// the cursor's columns, in `RowId` order.
    ///
    /// # Errors
    ///
    /// `Cancelled` when the query was cancelled; `SnapshotTooOld`; a storage read error.
    pub fn next_batch(&mut self) -> Result<Option<Batch>> {
        if self.pos >= self.entries.len() {
            return Ok(None);
        }
        rizzdb_core::check_query_cancel()?;
        if self.columns.is_empty() {
            // Row ids only: as wide as the rows' count allows.
            self.next_rows = self.txn.engine.stream_batch_rows();
        }
        let end = self
            .pos
            .saturating_add(self.next_rows.max(1))
            .min(self.entries.len());
        let part = &self.entries[self.pos..end];
        self.pos = end;
        if self.columns.is_empty() {
            return Ok(Some(Batch {
                row_ids: part.iter().map(|(id, _)| *id).collect(),
                columns: Vec::new(),
            }));
        }
        let own: Vec<(RowId, &Row)> = part
            .iter()
            .filter_map(|(id, row)| row.as_ref().map(|r| (*id, r)))
            .collect();
        let ids: Vec<RowId> = part
            .iter()
            .filter(|(_, row)| row.is_none())
            .map(|(id, _)| *id)
            .collect();
        let (def, columns) = (&self.def, &self.columns[..]);
        let batch = self.txn.guarded(Some(self.table), || {
            let committed = if ids.is_empty() {
                Batch {
                    row_ids: Vec::new(),
                    columns: columns
                        .iter()
                        .map(|c| Column::empty(def.columns[c.index()].data_type))
                        .collect(),
                }
            } else {
                let authority = self.txn.reader_of(self.table);
                self.txn.fetch_from_store(&*authority, def, &ids, columns)?
            };
            Ok(crate::index::merge_batch(committed, &own, def, columns))
        })?;
        if !batch.row_ids.is_empty() {
            let width = rizzdb_core::query_memory::batch_bytes(&batch) / batch.row_ids.len();
            self.next_rows =
                (BATCH_BYTES / width.max(1)).clamp(1, self.txn.engine.stream_batch_rows());
        }
        Ok(Some(batch))
    }

    /// Every remaining batch as one, charged to the query memory pool as it grows.
    ///
    /// # Errors
    ///
    /// As [`RowCursor::next_batch`]; `MemoryBudgetExceeded`.
    pub fn collect_batch(mut self) -> Result<Batch> {
        let mut budget = ReadBudget::new();
        let mut out: Option<Batch> = None;
        while let Some(batch) = self.next_batch()? {
            match &mut out {
                None => out = Some(batch),
                Some(dst) => {
                    budget.grow(rizzdb_core::query_memory::batch_bytes(&batch))?;
                    let n = batch.row_ids.len();
                    dst.row_ids.extend_from_slice(&batch.row_ids);
                    for (col, src) in dst.columns.iter_mut().zip(&batch.columns) {
                        col.append(src, 0..n);
                    }
                }
            }
        }
        Ok(out.unwrap_or_else(|| Batch {
            row_ids: Vec::new(),
            columns: self
                .columns
                .iter()
                .map(|c| Column::empty(self.def.columns[c.index()].data_type))
                .collect(),
        }))
    }
}

impl Iterator for RowCursor<'_> {
    type Item = Result<Batch>;

    fn next(&mut self) -> Option<Result<Batch>> {
        if self.failed {
            return None;
        }
        let next = self.next_batch().transpose();
        if matches!(next, Some(Err(_))) {
            self.failed = true;
        }
        next
    }
}
