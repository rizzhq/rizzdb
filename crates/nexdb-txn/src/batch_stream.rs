//! Batch streams (Phase 21 spec, "Streaming"; work item 8a): a table's visible rows at a
//! transaction's snapshot as a sequence of [`Batch`]es, with the write-set overlay.
//!
//! A stream holds one cursor of the table ([`crate::table::TableReader::scan`]) and pulls
//! chunks of `work_batch` items from it, each under the transaction's read guard, until a
//! batch is full or the table is exhausted. After each chunk it merges the transaction's own
//! rows of the table up to the chunk's `examined_through` (all of them at the end) with
//! [`crate::txn::overlay`]'s semantics: a committed row the write set holds is dropped; own
//! inserts and updates that pass the filter are added, in `RowId` order. A chunk can bring
//! more rows than the current batch still takes: the surplus is kept (full batches wait in a
//! queue), so no batch holds more than `EngineConfig::stream_batch_rows` rows.
//!
//! No engine lock is held between `next()` calls (ADR 0019). The stream borrows the `Txn`,
//! whose pin keeps the snapshot readable; an LSM cursor keeps its root (and so the files of
//! runs retired meanwhile) until the stream is dropped.

use std::collections::VecDeque;

use nexdb_core::{Batch, Column, ColumnId, Result, Row, RowId, TableDef, TableId, ValueRange};

use crate::table::{ChunkedRead, Fetched, Projection, RowIdRange};
use crate::txn::{Txn, WriteOp};

/// A table's visible rows as batches of columns, in `RowId` order ([`Txn::table_columns`],
/// [`Txn::rows`]). Each batch has at most `EngineConfig::stream_batch_rows` rows and at least
/// one unless it is the last; a stream yields at least one batch. After an error the stream
/// ends.
pub struct BatchStream<'t> {
    txn: &'t Txn<'t>,
    table: TableId,
    def: &'t TableDef,
    /// The output columns (table columns of the snapshot's definition).
    columns: Vec<ColumnId>,
    /// The filter of own rows (committed rows are filtered by the cursor).
    filter: Option<&'t ValueRange>,
    cursor: Box<dyn ChunkedRead + 't>,
    /// The table's entries of the write set, ascending.
    own: Vec<(RowId, &'t WriteOp)>,
    /// The first entry of `own` not yet merged.
    next_own: usize,
    /// Full batches not yet returned (the carry-over).
    ready: VecDeque<Batch>,
    /// The batch being filled.
    current: Batch,
    batch_rows: usize,
    /// The cursor is exhausted (every own row merged).
    exhausted: bool,
    /// Nothing more to return.
    finished: bool,
    yielded: bool,
    batches: usize,
    /// Phase 25 (item A0): the stream's counters (`stream_rows_*`), added to the engine's
    /// and this thread's captures when the stream drops.
    stats: crate::ScanStats,
}

impl std::fmt::Debug for BatchStream<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BatchStream")
            .field("table", &self.table)
            .field("columns", &self.columns)
            .field("batch_rows", &self.batch_rows)
            .field("batches", &self.batches)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl<'t> BatchStream<'t> {
    /// A stream of `columns` (or every column of the snapshot's definition: `None`) of `t`,
    /// keeping rows whose `filter` column lies in its range: through the table's projected
    /// scan, or with `row_path` through its whole-row scan (no filter), the batches holding
    /// only `columns`. Runs under the caller's read guard (opening the cursor may read).
    pub(crate) fn open(
        txn: &'t Txn<'t>,
        t: TableId,
        columns: Option<&'t [ColumnId]>,
        row_path: bool,
        filter: Option<&'t ValueRange>,
    ) -> Result<Self> {
        let store = &*txn.catalog;
        let def = store.catalog.table_def(txn.snapshot.catalog_version, t)?;
        let reader = &*store.table(t).reader;
        let ts = txn.snapshot.read_ts;
        let (cursor, columns) = match (columns, row_path) {
            (Some(columns), false) => (
                reader.scan(
                    ts,
                    RowIdRange::all(),
                    Projection::Columns { def, columns },
                    filter,
                )?,
                columns.to_vec(),
            ),
            (columns, _) => {
                debug_assert!(filter.is_none(), "a row-path stream has no filter");
                let columns = match columns {
                    Some(columns) => {
                        crate::chunked::column_positions(def, columns, None)?;
                        columns.to_vec()
                    }
                    None => (0..def.columns.len())
                        .map(|c| ColumnId::new(u16::try_from(c).expect("column count fits u16")))
                        .collect(),
                };
                (
                    reader.scan(ts, RowIdRange::all(), Projection::Rows, None)?,
                    columns,
                )
            }
        };
        Ok(Self::over(txn, t, def, columns, filter, cursor))
    }

    /// A stream of `columns` of `t` over `cursor`, with `txn`'s own writes of `t` overlaid.
    fn over(
        txn: &'t Txn<'t>,
        t: TableId,
        def: &'t TableDef,
        columns: Vec<ColumnId>,
        filter: Option<&'t ValueRange>,
        cursor: Box<dyn ChunkedRead + 't>,
    ) -> Self {
        let own = txn
            .writes
            .range((t, RowId::new(0))..)
            .take_while(|((wt, _), _)| *wt == t)
            .map(|((_, id), op)| (*id, op))
            .collect();
        let current = empty_batch(def, &columns);
        Self {
            txn,
            table: t,
            def,
            columns,
            filter,
            cursor,
            own,
            next_own: 0,
            ready: VecDeque::new(),
            current,
            batch_rows: txn.engine.stream_batch_rows(),
            exhausted: false,
            finished: false,
            yielded: false,
            batches: 0,
            stats: crate::ScanStats::default(),
        }
    }

    /// **Measurement only** (Phase 25 item A0, "the per-row `BatchStream::pull` cost"): a
    /// stream of `columns` of `t` whose cursor hands out `chunks` as they are, one per
    /// `next_chunk` call, each with its last row id as `examined_through`, so draining it
    /// times the stream's own work (today's per-row copy) without a storage read.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`.
    #[doc(hidden)]
    pub fn replay(
        txn: &'t Txn<'t>,
        t: TableId,
        columns: &[ColumnId],
        chunks: Vec<Batch>,
    ) -> Result<Self> {
        let def = txn
            .catalog
            .catalog
            .table_def(txn.snapshot.catalog_version, t)?;
        crate::chunked::column_positions(def, columns, None)?;
        Ok(Self::over(
            txn,
            t,
            def,
            columns.to_vec(),
            None,
            Box::new(Replay(chunks.into())),
        ))
    }

    /// The batches returned so far.
    pub fn batches(&self) -> usize {
        self.batches
    }

    /// Moves `current` to `ready` once it is full.
    fn full_check(&mut self) {
        if self.current.row_ids.len() >= self.batch_rows {
            let next = empty_batch(self.def, &self.columns);
            self.ready
                .push_back(std::mem::replace(&mut self.current, next));
        }
    }

    /// Adds the own rows with `RowId` below `id` (`Some`) or all remaining (`None`); `through`:
    /// at or below.
    fn merge_own(&mut self, bound: Option<RowId>, through: bool) {
        while let Some((id, op)) = self.own.get(self.next_own).copied() {
            let below = match bound {
                None => true,
                Some(b) if through => id <= b,
                Some(b) => id < b,
            };
            if !below {
                return;
            }
            self.next_own += 1;
            let (WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)) = op
            else {
                continue;
            };
            if self
                .filter
                .is_some_and(|f| !f.matches(row.slot(self.def, f.column)))
            {
                continue;
            }
            self.push_row(id, row);
        }
    }

    fn written(&self, id: RowId) -> bool {
        self.own.binary_search_by_key(&id, |(w, _)| *w).is_ok()
    }

    fn push_row(&mut self, id: RowId, row: &Row) {
        self.current.row_ids.push(id);
        for (col, c) in self.current.columns.iter_mut().zip(&self.columns) {
            col.push(row.slot(self.def, *c));
        }
        self.full_check();
    }

    /// One chunk of the cursor, merged.
    fn pull(&mut self) -> Result<()> {
        let chunk = self.cursor.next_chunk(self.txn.engine.work_batch())?;
        match chunk.fetched {
            Fetched::Columns(batch) => {
                for (j, id) in batch.row_ids.iter().enumerate() {
                    self.merge_own(Some(*id), false);
                    if self.written(*id) {
                        continue;
                    }
                    self.current.row_ids.push(*id);
                    for (col, src) in self.current.columns.iter_mut().zip(&batch.columns) {
                        col.push_from(src, j);
                    }
                    self.stats.stream_rows_per_row += 1;
                    self.full_check();
                }
            }
            Fetched::Rows(rows) => {
                for (id, _, row) in rows {
                    self.merge_own(Some(id), false);
                    if !self.written(id) {
                        self.stats.stream_rows_per_row += 1;
                        self.push_row(id, &row);
                    }
                }
            }
        }
        if !chunk.more {
            self.merge_own(None, false);
            self.exhausted = true;
        } else if let Some(through) = chunk.examined_through {
            self.merge_own(Some(through), true);
        }
        Ok(())
    }
}

impl Drop for BatchStream<'_> {
    fn drop(&mut self) {
        self.txn.engine.lsm_env.counters.scan.add(&self.stats);
    }
}

/// [`BatchStream::replay`]'s cursor: the given chunks, in order.
struct Replay(VecDeque<Batch>);

impl ChunkedRead for Replay {
    fn next_chunk(&mut self, max: usize) -> Result<crate::table::ReadChunk> {
        crate::chunked::check_chunk_max(max)?;
        let batch = self.0.pop_front().unwrap_or(Batch {
            row_ids: Vec::new(),
            columns: Vec::new(),
        });
        Ok(crate::table::ReadChunk {
            examined_through: batch.row_ids.last().copied(),
            fetched: Fetched::Columns(batch),
            more: !self.0.is_empty(),
        })
    }
}

fn empty_batch(def: &TableDef, columns: &[ColumnId]) -> Batch {
    Batch {
        row_ids: Vec::new(),
        columns: columns
            .iter()
            .map(|c| Column::empty(def.columns[c.index()].data_type))
            .collect(),
    }
}

impl Iterator for BatchStream<'_> {
    type Item = Result<Batch>;

    /// The next batch: pulls chunks, under one read guard, until a batch is full or the table
    /// is exhausted (`SnapshotTooOld` once the pin is excluded).
    fn next(&mut self) -> Option<Result<Batch>> {
        if self.finished {
            return None;
        }
        // Under the read guard even when the batch is already buffered: a pin excluded since
        // reports `SnapshotTooOld`.
        let (txn, t) = (self.txn, self.table);
        let pulled = txn.guarded(Some(t), || {
            while self.ready.is_empty() && !self.exhausted {
                self.pull()?;
            }
            Ok(())
        });
        if let Err(e) = pulled {
            self.finished = true;
            return Some(Err(e));
        }
        let batch = match self.ready.pop_front() {
            Some(b) => b,
            None => {
                // Exhausted: the rest, or one empty batch if nothing was returned.
                self.finished = true;
                if self.current.row_ids.is_empty() && self.yielded {
                    return None;
                }
                std::mem::replace(&mut self.current, empty_batch(self.def, &self.columns))
            }
        };
        if self.exhausted && self.ready.is_empty() && self.current.row_ids.is_empty() {
            self.finished = true;
        }
        self.yielded = true;
        self.batches += 1;
        Some(Ok(batch))
    }
}

/// Every batch of `stream` appended into one (`Txn::scan_table_columns`).
///
/// # Errors
///
/// The first batch's error.
pub(crate) fn collect(mut stream: BatchStream<'_>) -> Result<Batch> {
    let mut out = empty_batch(stream.def, &stream.columns);
    for batch in stream.by_ref() {
        let batch = batch?;
        for j in 0..batch.row_ids.len() {
            out.row_ids.push(batch.row_ids[j]);
            for (col, src) in out.columns.iter_mut().zip(&batch.columns) {
                col.push_from(src, j);
            }
        }
    }
    Ok(out)
}
