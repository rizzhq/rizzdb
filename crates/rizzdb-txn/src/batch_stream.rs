//! Batch streams: a table's visible rows at a transaction's snapshot as a sequence of
//! [`Batch`]es, with the write-set overlay.
//!
//! A stream holds one cursor of the table ([`crate::table::TableReader::scan`]) and pulls
//! chunks of `work_batch` items from it, each under the transaction's read guard, until a
//! batch is full or the table is exhausted. After each chunk it merges the transaction's own
//! rows of the table up to the chunk's `examined_through` (all of them at the end) with
//! [`crate::txn::overlay`]'s semantics: a committed row the write set holds is dropped; own
//! inserts and updates that pass the filter are added, in `RowId` order. A chunk can bring
//! more rows than the current batch still takes: the surplus is kept (full batches wait in a
//! queue), so no batch holds more than `EngineConfig::stream_batch_rows` rows, and a batch is
//! handed over once it holds about [`crate::chunked::CHUNK_BYTES`] of values, so wide rows
//! cannot make one batch the whole table (docs/internals/query-execution.md). The first
//! batches built from several chunks are smaller ([`FIRST_BATCH_ROWS`], then four times as
//! many each).
//!
//! A column chunk is passed in one of three ways, each counted:
//! - **move-through** (`stream_rows_moved`): the chunk has no own write in its id range (the
//!   next unmerged own write's `RowId` is above its `examined_through`), the current batch is
//!   empty and the chunk holds at least `stream_batch_rows / 8` rows, or 128 (or as many as the
//!   batch being built would take): its `Batch` is the next
//!   batch returned, without a copy, split only beyond `stream_batch_rows`;
//! - **bulk append** (`stream_rows_bulk`): no own write in range otherwise: the chunk is
//!   appended column by column with `Column::append`, row ids included, up to
//!   `stream_batch_rows` a batch;
//! - **per row** (`stream_rows_per_row`): a chunk with an own write in range, and every row
//!   chunk, merged row by row as before.
//!
//! No engine lock is held between `next()` calls (ADR-0019). The stream borrows the `Txn`,
//! whose pin keeps the snapshot readable; an LSM cursor keeps its root (and so the files of
//! runs retired meanwhile) until the stream is dropped.

use std::collections::VecDeque;

use rizzdb_core::{Batch, Column, ColumnId, Result, Row, RowId, TableDef, TableId, ValueRange};

use crate::table::{ChunkedRead, Fetched, Projection, RowIdRange};
use crate::txn::{Txn, WriteOp};

/// The rows of a stream's first batch built from several chunks. A statement that needs few
/// rows over a filter few rows pass gets them after the chunks that hold these, not after a
/// full batch of passing rows; the size grows by four a batch, so a whole scan builds a
/// few small batches more.
const FIRST_BATCH_ROWS: usize = 64;

/// A chunk of at least this many rows (or an eighth of `stream_batch_rows`, if that is
/// less) is passed on as a batch of its own. A copy costs more than a small batch does:
/// columns of dictionary codes are appended string by string when the batch being built
/// holds another dictionary, and a columnar scan ends such a chunk at its row group's end.
const MOVED_ROWS: usize = 128;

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
    filter: Vec<ValueRange>,
    /// Text predicates (`LIKE` / `NOT LIKE`) of own rows.
    text_filters: Vec<rizzdb_core::TextFilter>,
    /// Typed JSON path predicates of own rows.
    json_filters: Vec<rizzdb_core::JsonPathFilter>,
    /// Projected JSON subcolumns appended after `columns`.
    json_projs: Vec<rizzdb_core::JsonPathProj>,
    cursor: Box<dyn ChunkedRead + 't>,
    /// The table's active (non-`Cancelled`) entries across in-memory and spilled writes, ascending.
    own: crate::txn::TableWriteIter<'t>,
    /// Full batches not yet returned (the carry-over).
    ready: VecDeque<Batch>,
    /// The batch being filled.
    current: Batch,
    /// About the bytes of the values in `current`.
    current_bytes: usize,
    batch_rows: usize,
    /// The rows at which the batch being filled is handed over: [`FIRST_BATCH_ROWS`] at
    /// first, four times as many after each such batch, up to `batch_rows`.
    target: usize,
    /// The cursor is exhausted (every own row merged).
    exhausted: bool,
    /// Nothing more to return.
    finished: bool,
    yielded: bool,
    batches: usize,
    /// The stream's counters (`stream_rows_*`), added to the engine's and this thread's
    /// captures when the stream drops.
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
        filter: &[ValueRange],
    ) -> Result<Self> {
        Self::open_filtered(txn, t, columns, row_path, filter, &[])
    }

    /// Like [`BatchStream::open`], additionally pushing `text_filters` into the storage cursor
    /// and applying them to the transaction's own buffered writes.
    pub(crate) fn open_filtered(
        txn: &'t Txn<'t>,
        t: TableId,
        columns: Option<&'t [ColumnId]>,
        row_path: bool,
        filter: &[ValueRange],
        text_filters: &[rizzdb_core::TextFilter],
    ) -> Result<Self> {
        Self::open_with_json(txn, t, columns, row_path, filter, text_filters, &[], &[])
    }

    /// Like [`BatchStream::open_filtered`], additionally pushing typed JSON path filters and
    /// subcolumn projections into the storage cursor and own-writes overlay (docs/internals/indexes-and-segments.md).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_with_json(
        txn: &'t Txn<'t>,
        t: TableId,
        columns: Option<&'t [ColumnId]>,
        row_path: bool,
        filter: &[ValueRange],
        text_filters: &[rizzdb_core::TextFilter],
        json_filters: &[rizzdb_core::JsonPathFilter],
        json_projs: &[rizzdb_core::JsonPathProj],
    ) -> Result<Self> {
        let store = txn.catalog_view();
        let def = store
            .catalog
            .table_def(txn.effective_catalog_version(), t)?;
        let reader = &*store.table(t).reader;
        let ts = txn.snapshot.read_ts;
        let stmt = txn.statement();
        let (cursor, columns) = match (columns, row_path) {
            (Some(columns), false) => (
                reader.scan(
                    ts,
                    crate::table::ScanRequest {
                        range: RowIdRange::all(),
                        projection: Projection::Columns { def, columns },
                        filter,
                        text_filters,
                        json_filters,
                        json_projs,
                        resources: Some(stmt),
                    },
                )?,
                columns.to_vec(),
            ),
            (columns, _) => {
                debug_assert!(
                    filter.is_empty()
                        && text_filters.is_empty()
                        && json_filters.is_empty()
                        && json_projs.is_empty(),
                    "a row-path stream has no filter"
                );
                let columns = match columns {
                    Some(columns) => {
                        crate::chunked::column_positions(def, columns, &[])?;
                        columns.to_vec()
                    }
                    None => (0..def.columns.len())
                        .map(|c| ColumnId::new(u16::try_from(c).expect("column count fits u16")))
                        .collect(),
                };
                (
                    reader.scan(
                        ts,
                        crate::table::ScanRequest::rows(RowIdRange::all()).with_resources(stmt),
                    )?,
                    columns,
                )
            }
        };
        Self::over(
            txn,
            t,
            def,
            columns,
            filter,
            text_filters,
            json_filters,
            json_projs,
            cursor,
        )
    }

    /// A stream of `columns` of `t` over `cursor`, with `txn`'s own writes of `t` (both
    /// in-memory and spilled, `docs/internals/mvcc-and-transactions.md`) overlaid.
    #[allow(clippy::too_many_arguments)]
    fn over(
        txn: &'t Txn<'t>,
        t: TableId,
        def: &'t TableDef,
        columns: Vec<ColumnId>,
        filter: &[ValueRange],
        text_filters: &[rizzdb_core::TextFilter],
        json_filters: &[rizzdb_core::JsonPathFilter],
        json_projs: &[rizzdb_core::JsonPathProj],
        cursor: Box<dyn ChunkedRead + 't>,
    ) -> Result<Self> {
        let own = txn.state.overlay.table_iter(t)?;
        let current = empty_batch(def, &columns, json_projs);
        Ok(Self {
            txn,
            table: t,
            def,
            columns,
            filter: filter.to_vec(),
            text_filters: text_filters.to_vec(),
            json_filters: json_filters.to_vec(),
            json_projs: json_projs.to_vec(),
            cursor,
            own,
            ready: VecDeque::new(),
            current,
            current_bytes: 0,
            batch_rows: txn.engine.stream_batch_rows(),
            target: txn.engine.stream_batch_rows().min(FIRST_BATCH_ROWS),
            exhausted: false,
            finished: false,
            yielded: false,
            batches: 0,
            stats: crate::ScanStats::default(),
        })
    }

    /// **Measurement only:** a stream of `columns` of `t` whose cursor hands out `chunks` as
    /// they are, one per `next_chunk` call, each with its last row id as `examined_through`,
    /// so draining it times the stream's own work without a storage read. With the `testing`
    /// feature only (the `verify` bench's `scan-costs`).
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn replay(
        txn: &'t Txn<'t>,
        t: TableId,
        columns: &[ColumnId],
        chunks: Vec<Batch>,
    ) -> Result<Self> {
        let chunks = chunks
            .into_iter()
            .map(|b| {
                let through = b.row_ids.last().copied();
                (b, through)
            })
            .collect();
        Self::replay_through(txn, t, columns, chunks)
    }

    /// **Test support:** [`BatchStream::replay`] with each chunk's `examined_through` given.
    /// The chunks must hold the table's committed rows at the snapshot, ascending, each
    /// `examined_through` at or above its chunk's last row id and below the next chunk's
    /// first.
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `UnknownColumnName`.
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn replay_through(
        txn: &'t Txn<'t>,
        t: TableId,
        columns: &[ColumnId],
        chunks: Vec<(Batch, Option<RowId>)>,
    ) -> Result<Self> {
        let def = txn
            .catalog_view()
            .catalog
            .table_def(txn.effective_catalog_version(), t)?;
        crate::chunked::column_positions(def, columns, &[])?;
        Self::over(
            txn,
            t,
            def,
            columns.to_vec(),
            &[],
            &[],
            &[],
            &[],
            Box::new(Replay(chunks.into())),
        )
    }

    /// The batches returned so far.
    pub fn batches(&self) -> usize {
        self.batches
    }

    /// Byte bound for splitting a columnar move-through batch: [`crate::chunked::CHUNK_BYTES`]
    /// when unmetered or when `batch` already fits in the statement's remaining query memory
    /// budget, otherwise half the remaining budget so oversized columnar chunks split cleanly
    /// before batch charging trips `MemoryBudgetExceeded` ahead of downstream spilling operators
    /// (`docs/internals/query-execution.md`, `ADR-0080`).
    fn move_through_byte_limit(&self, batch: &Batch) -> usize {
        let stmt = self.txn.statement();
        if let Some(rem) = stmt
            .is_some()
            .then(|| stmt.get().remaining_bytes())
            .flatten()
            && rizzdb_core::query_memory::batch_bytes(batch) > rem
        {
            return crate::chunked::CHUNK_BYTES.min(rem / 2);
        }
        crate::chunked::CHUNK_BYTES
    }

    /// Moves `current` to `ready` once it is full: `target` rows or about
    /// [`crate::chunked::CHUNK_BYTES`] of values.
    fn full_check(&mut self) {
        if self.current.row_ids.len() >= self.target
            || self.current_bytes >= crate::chunked::CHUNK_BYTES
        {
            self.hand_over();
            self.target = self.target.saturating_mul(4).min(self.batch_rows);
        }
    }

    /// Moves `current`, however few rows it holds, to `ready`.
    fn hand_over(&mut self) {
        let next = empty_batch(self.def, &self.columns, &self.json_projs);
        self.ready
            .push_back(std::mem::replace(&mut self.current, next));
        self.current_bytes = 0;
    }

    /// Adds the own rows with `RowId` below `id` (`Some`) or all remaining (`None`); `through`:
    /// at or below.
    fn merge_own(&mut self, bound: Option<RowId>, through: bool) -> Result<()> {
        while let Some(id) = self.own.peek_id() {
            let below = match bound {
                None => true,
                Some(b) if through => id <= b,
                Some(b) => id < b,
            };
            if !below {
                return Ok(());
            }
            let Some((_, op)) = self.own.next_entry()? else {
                break;
            };
            let (WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..)) =
                op.as_ref()
            else {
                continue;
            };
            let mut pass = true;
            for f in &self.filter {
                let v = self.txn.resolve_slot(row, self.def, f.column)?;
                if !f.matches(&v) {
                    pass = false;
                    break;
                }
            }
            if !pass {
                continue;
            }
            for f in &self.text_filters {
                let v = self.txn.resolve_slot(row, self.def, f.column)?;
                if !f.matches(&v) {
                    pass = false;
                    break;
                }
            }
            if !pass {
                continue;
            }
            for f in &self.json_filters {
                let v = self.txn.resolve_slot(row, self.def, f.column)?;
                if !f.matches(&v) {
                    pass = false;
                    break;
                }
            }
            if !pass {
                continue;
            }
            self.push_row(id, row)?;
        }
        Ok(())
    }

    fn written(&self, id: RowId) -> bool {
        debug_assert!(
            self.own.peek_id().is_none_or(|p| p >= id),
            "merge_own(Some(id), false) must run before written(id)"
        );
        self.own.peek_id() == Some(id)
    }

    fn push_row(&mut self, id: RowId, row: &Row) -> Result<()> {
        self.current.row_ids.push(id);
        let mut bytes = 8;
        for (col, c) in self.current.columns.iter_mut().zip(&self.columns) {
            let v = self.txn.resolve_slot(row, self.def, *c)?;
            bytes += rizzdb_core::query_memory::value_bytes(&v);
            col.push(&v);
        }
        self.current_bytes = self.current_bytes.saturating_add(bytes);
        let base = self.columns.len();
        for (p_idx, jp) in self.json_projs.iter().enumerate() {
            let v = self.txn.resolve_slot(row, self.def, jp.column)?;
            let extracted = jp.eval(&v)?;
            self.current_bytes = self
                .current_bytes
                .saturating_add(rizzdb_core::query_memory::value_bytes(&extracted));
            self.current.columns[base + p_idx].push(&extracted);
        }
        self.full_check();
        Ok(())
    }

    /// Whether no unmerged own write falls at or below `through` (a chunk's `examined_through`;
    /// `None`: nothing examined, so only a write set with nothing left qualifies).
    fn no_own_write_through(&self, through: Option<RowId>) -> bool {
        match self.own.peek_id() {
            None => true,
            Some(id) => through.is_some_and(|t| id > t),
        }
    }

    /// Hands a chunk's `batch` over as the next batch (`current` is empty, so the order holds):
    /// whole, or split at `stream_batch_rows` beyond it (the parts copied by `Column::append`).
    fn move_through(&mut self, batch: Batch) {
        debug_assert!(
            self.current.row_ids.is_empty(),
            "move-through from an empty batch"
        );
        let n = batch.row_ids.len();
        self.stats.stream_rows_moved += n as u64;
        let step = self.batch_rows.min(rows_within_bytes(
            &batch,
            self.move_through_byte_limit(&batch),
        ));
        if n <= step {
            self.ready.push_back(batch);
            return;
        }
        for from in (0..n).step_by(step) {
            let to = (from + step).min(n);
            let mut part = empty_batch(self.def, &self.columns, &self.json_projs);
            part.row_ids.extend_from_slice(&batch.row_ids[from..to]);
            for (col, src) in part.columns.iter_mut().zip(&batch.columns) {
                col.append(src, from..to);
            }
            self.ready.push_back(part);
        }
    }

    /// Appends a chunk's `batch` to `current` column by column, a batch at a time.
    fn bulk_append(&mut self, batch: &Batch) {
        let n = batch.row_ids.len();
        self.stats.stream_rows_bulk += n as u64;
        let per_row = row_bytes(batch);
        let mut j = 0;
        while j < n {
            let by_bytes =
                (crate::chunked::CHUNK_BYTES.saturating_sub(self.current_bytes) / per_row).max(1);
            let take = (n - j)
                .min(self.target - self.current.row_ids.len())
                .min(by_bytes);
            self.current
                .row_ids
                .extend_from_slice(&batch.row_ids[j..j + take]);
            for (col, src) in self.current.columns.iter_mut().zip(&batch.columns) {
                col.append(src, j..j + take);
            }
            j += take;
            self.current_bytes = self.current_bytes.saturating_add(take * per_row);
            self.full_check();
        }
    }

    /// One chunk of the cursor, merged.
    fn pull(&mut self) -> Result<()> {
        let chunk = self.cursor.next_chunk(self.txn.engine.work_batch())?;
        match chunk.fetched {
            Fetched::Columns(batch) if self.no_own_write_through(chunk.examined_through) => {
                debug_assert!(
                    batch.row_ids.is_empty()
                        || batch.columns.len() == self.columns.len() + self.json_projs.len(),
                    "the stream's columns"
                );
                debug_assert!(
                    chunk.examined_through.is_some() || batch.row_ids.is_empty(),
                    "a column chunk with rows examined them"
                );
                if batch.row_ids.is_empty() {
                    // Nothing to pass.
                } else if batch.row_ids.len()
                    >= (self.batch_rows / 8).min(MOVED_ROWS).clamp(1, self.target)
                {
                    // The rows before it are a batch of their own, however few.
                    if !self.current.row_ids.is_empty() {
                        self.hand_over();
                    }
                    self.move_through(batch);
                } else {
                    self.bulk_append(&batch);
                }
            }
            Fetched::Columns(batch) => {
                let per_row = row_bytes(&batch);
                for (j, id) in batch.row_ids.iter().enumerate() {
                    self.merge_own(Some(*id), false)?;
                    if self.written(*id) {
                        continue;
                    }
                    self.current.row_ids.push(*id);
                    for (col, src) in self.current.columns.iter_mut().zip(&batch.columns) {
                        col.push_from(src, j);
                    }
                    self.stats.stream_rows_per_row += 1;
                    self.current_bytes = self.current_bytes.saturating_add(per_row);
                    self.full_check();
                }
            }
            Fetched::Rows(rows) => {
                for (id, _, row) in rows {
                    self.merge_own(Some(id), false)?;
                    if !self.written(id) {
                        self.stats.stream_rows_per_row += 1;
                        self.push_row(id, &row)?;
                    }
                }
            }
        }
        if !chunk.more {
            self.merge_own(None, false)?;
            self.exhausted = true;
        } else if let Some(through) = chunk.examined_through {
            self.merge_own(Some(through), true)?;
        }
        Ok(())
    }
}

/// About the bytes of one row of `batch` (its average; at least 1).
fn row_bytes(batch: &Batch) -> usize {
    (rizzdb_core::query_memory::batch_bytes(batch) / batch.row_ids.len().max(1)).max(1)
}

/// The rows of `batch` that fit in about `byte_limit` (at least 1).
fn rows_within_bytes(batch: &Batch, byte_limit: usize) -> usize {
    (byte_limit / row_bytes(batch)).max(1)
}

impl Drop for BatchStream<'_> {
    fn drop(&mut self) {
        self.txn.engine.lsm_env.counters.scan.add(&self.stats);
    }
}

/// [`BatchStream::replay`]'s cursor: the given chunks, in order.
#[cfg(feature = "testing")]
struct Replay(VecDeque<(Batch, Option<RowId>)>);

#[cfg(feature = "testing")]
impl ChunkedRead for Replay {
    fn next_chunk(&mut self, max: usize) -> Result<crate::table::ReadChunk> {
        crate::chunked::check_chunk_max(max)?;
        let (batch, examined_through) = self.0.pop_front().unwrap_or((
            Batch {
                row_ids: Vec::new(),
                columns: Vec::new(),
            },
            None,
        ));
        Ok(crate::table::ReadChunk {
            examined_through,
            examined_key: None,
            fetched: Fetched::Columns(batch),
            more: !self.0.is_empty(),
        })
    }
}

fn empty_batch(
    def: &TableDef,
    columns: &[ColumnId],
    json_projs: &[rizzdb_core::JsonPathProj],
) -> Batch {
    let mut cols: Vec<Column> = columns
        .iter()
        .map(|c| Column::empty(def.columns[c.index()].data_type))
        .collect();
    for jp in json_projs {
        cols.push(Column::empty(jp.target_type));
    }
    Batch {
        row_ids: Vec::new(),
        columns: cols,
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
                std::mem::replace(
                    &mut self.current,
                    empty_batch(self.def, &self.columns, &self.json_projs),
                )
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
    let mut out = empty_batch(stream.def, &stream.columns, &stream.json_projs);
    for batch in stream.by_ref() {
        let batch = batch?;
        let n = batch.row_ids.len();
        out.row_ids.extend_from_slice(&batch.row_ids);
        for (col, src) in out.columns.iter_mut().zip(&batch.columns) {
            col.append(src, 0..n);
        }
    }
    Ok(out)
}
