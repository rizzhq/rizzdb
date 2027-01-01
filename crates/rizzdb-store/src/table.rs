//! The narrowed table-storage traits (docs/internals/storage-and-wal.md): the transaction engine reaches a
//! table's authoritative rows through [`TableReader`] (11 snapshot-read methods), [`ApplySink`]
//! (the commit apply), [`DurableComponent`] (the manifest component), [`Gc`] (version GC) and the
//! test-only [`TableProbe`].
//!
//! Rules (README invariants 1, 4, 5; docs/internals/mvcc-and-transactions.md as amended by docs/internals/storage-and-wal.md): a table's storage holds
//! committed data only (transactions overlay their own writes), identifies rows by `RowId`, and
//! answers reads only for snapshots inside its coverage. All methods take `&self`;
//! implementations synchronize internally, and a table lock is never held together with an index
//! lock.

use rizzdb_core::{
    Batch, ColumnId, Error, IndexDef, IndexId, JsonPathFilter, JsonPathProj, Key, KeyRange, Result,
    Row, RowChunk, RowId, TableDef, TextFilter, Timestamp, Value, ValueRange,
};
use rizzdb_log::files::FileId;
#[cfg(feature = "testing")]
use rizzdb_sync::locks::WORK_BOUND;

use crate::authority::{
    Applied, CheckpointTicket, ComponentEdit, ComponentFiles, RetainedBatch, TableComponent,
};
use crate::lsm::LsmAuthority;
use crate::stats::PruneStep;

/// Which columns a read returns (docs/internals/storage-and-wal.md docs/internals/storage-and-wal.md).
#[derive(Clone, Copy, Debug)]
pub enum Projection<'a> {
    /// Whole stored rows (the caller conforms them to its definition).
    Rows,
    /// Whole stored rows filtered by `ValueRange`s using `def` (skips decoding non-matching rows
    /// on LSM storage when possible).
    FilteredRows {
        /// The reader's definition of the table.
        def: &'a TableDef,
    },
    /// `columns` of `def` (the reader's definition), in this order, as a `Batch`. Stored rows
    /// of older shapes read missing slots as the slot's default (`Row::slot`). The storage
    /// may skip decoding every other column.
    Columns {
        /// The reader's definition of the table.
        def: &'a TableDef,
        /// The requested columns, in output order.
        columns: &'a [ColumnId],
    },
}

/// Block-cache fill policy for point/batch reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadCache {
    /// Insert newly read blocks into the block cache (default OLTP/query behavior).
    Fill,
    /// Serve warm cache hits without inserting cold misses (bulk DML avoiding cache eviction).
    NoFill,
}

/// Traversal direction for ordered-index entry walks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanDir {
    /// Ascending entry-key order (resuming strictly after `resume`).
    Forward,
    /// Descending entry-key order (resuming strictly before `resume`).
    Reverse,
}

/// Metadata estimate queried from a table storage without performing I/O.
#[derive(Clone, Copy, Debug)]
pub enum EstimateRequest<'a> {
    /// Approximate distinct keys in persisted row-tree runs (memtables excluded).
    RunRows,
    /// Row versions currently held in memtables.
    MemtableRows,
    /// Approximate entries of ordered index `index` falling in `range` (run metadata only).
    IndexEntries {
        /// The ordered index.
        index: IndexId,
        /// The encoded entry-key range.
        range: &'a KeyRange,
    },
}

/// Parameters for [`TableReader::scan`].
#[derive(Clone, Debug)]
pub struct ScanRequest<'a, 'f> {
    /// `RowId` range to scan.
    pub range: RowIdRange,
    /// Output shape and optional definition for filtering/conforming.
    pub projection: Projection<'a>,
    /// Scalar column range filters pushed into storage.
    pub filter: &'f [ValueRange],
    /// `LIKE` / `NOT LIKE` text filters pushed into storage.
    pub text_filters: &'f [TextFilter],
    /// Typed JSON path filters pushed into columnar storage (docs/internals/indexes-and-segments.md).
    pub json_filters: &'f [JsonPathFilter],
    /// Typed JSON path projections pushed into columnar storage (docs/internals/indexes-and-segments.md).
    pub json_projs: &'f [JsonPathProj],
    /// Optional statement resources for pre-I/O `.blb` budgeting and cancellation (`ADR-0089`).
    pub resources: Option<rizzdb_core::ctx::SharedResources>,
}

impl<'a, 'f> ScanRequest<'a, 'f> {
    /// Unfiltered whole-row scan over `range`.
    pub const fn rows(range: RowIdRange) -> Self {
        Self {
            range,
            projection: Projection::Rows,
            filter: &[],
            text_filters: &[],
            json_filters: &[],
            json_projs: &[],
            resources: None,
        }
    }

    /// Filtered whole-row scan over the entire table using `def`.
    pub const fn filtered_rows(def: &'a TableDef, filter: &'f [ValueRange]) -> Self {
        Self {
            range: RowIdRange {
                after: None,
                until: None,
            },
            projection: Projection::FilteredRows { def },
            filter,
            text_filters: &[],
            json_filters: &[],
            json_projs: &[],
            resources: None,
        }
    }

    /// Projected column scan over `range` with scalar `filter`.
    pub const fn columns(
        range: RowIdRange,
        def: &'a TableDef,
        columns: &'a [ColumnId],
        filter: &'f [ValueRange],
    ) -> Self {
        Self {
            range,
            projection: Projection::Columns { def, columns },
            filter,
            text_filters: &[],
            json_filters: &[],
            json_projs: &[],
            resources: None,
        }
    }

    /// Attaches statement resources for pre-I/O `.blb` memory budgeting and cancellation.
    #[must_use]
    pub fn with_resources(mut self, res: rizzdb_core::ctx::SharedResources) -> Self {
        self.resources = Some(res);
        self
    }
}

/// Rows of one read, in the projection's shape; ascending `RowId` unless stated.
#[derive(Debug)]
pub enum Fetched {
    /// `Projection::Rows` or `Projection::FilteredRows`: each visible row with its commit
    /// timestamp.
    Rows(Vec<(RowId, Timestamp, Row)>),
    /// `Projection::Columns`: `row_ids` and one column per requested column.
    Columns(Batch),
}

/// A `RowId` range ([`RowIdRange::all`], [`RowIdRange::after`]), bounds on `sequence`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowIdRange {
    /// Exclusive lower bound.
    pub after: Option<RowId>,
    /// Inclusive upper bound.
    pub until: Option<RowId>,
}

impl RowIdRange {
    /// Every `RowId`.
    pub fn all() -> Self {
        Self {
            after: None,
            until: None,
        }
    }

    /// The `RowId`s after `id` (exclusive).
    pub fn after(id: RowId) -> Self {
        Self {
            after: Some(id),
            until: None,
        }
    }
}

/// One chunk of a chunked read.
#[derive(Debug)]
pub struct ReadChunk {
    /// The chunk's rows.
    pub fetched: Fetched,
    /// `scan`: the last row chain the chunk examined or skipped (`None` if none; see
    /// [`ChunkedRead::next_chunk`]); a stream overlays own writes up to it. `index_range`:
    /// always `None` (index order).
    pub examined_through: Option<RowId>,
    /// `index_range`: the last encoded entry key examined when `more` is `true` (so a caller can
    /// resume with `Bound::Excluded(key)` without re-encoding columns); `None` otherwise.
    pub examined_key: Option<Key>,
    /// Rows may follow.
    pub more: bool,
}

/// A chunked read at one snapshot. Holds no engine lock between calls (ADR-0019).
pub trait ChunkedRead {
    /// Examines at most `max` **units** (`scan`) or keys (`index_range`) under at most one lock
    /// hold of the table and returns the visible rows among them that pass the filter.
    ///
    /// # Errors
    ///
    /// `Unsupported` for `max == 0`; `Io`, `StorageCorrupted`, `SnapshotTooOld`.
    fn next_chunk(&mut self, max: usize) -> Result<ReadChunk>;
}

/// Narrowed snapshot-read interface of one table (docs/internals/storage-and-wal.md).
///
/// Every method reads at a `ts` in the table's coverage; the commit section never calls these
/// methods (`assert_outside_commit_section`).
pub trait TableReader: Send + Sync {
    /// The coverage lower bound: never above the version horizon (ADR-0017); rises in
    /// [`Gc::prune`] and [`DurableComponent::end_replay`].
    fn lower(&self) -> Timestamp;

    /// The row `id` visible at `ts`, whole.
    ///
    /// # Errors
    ///
    /// A storage read failed (`Io`, `StorageCorrupted`).
    fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>>;

    /// The visible rows among `ids` (strictly ascending; ids with no visible row are omitted),
    /// shaped by `projection` and using block-cache fill policy `cache`.
    ///
    /// # Errors
    ///
    /// `UnknownColumnName` for a projected column the definition does not have; as
    /// [`TableReader::get`] otherwise.
    fn multi_get(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        projection: Projection<'_>,
        cache: ReadCache,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Fetched>;

    /// Like [`TableReader::multi_get`] with `Projection::Columns`, also projecting typed JSON
    /// paths (`json_projs`) appended after `columns`. Columnar storages override this to gather
    /// shredded JSON subcolumns directly without reconstructing full JSON documents.
    ///
    /// # Errors
    ///
    /// As [`TableReader::multi_get`], plus JSON path evaluation errors.
    #[allow(clippy::too_many_arguments)]
    fn multi_get_columns_with_json(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        def: &TableDef,
        columns: &[ColumnId],
        json_projs: &[rizzdb_core::JsonPathProj],
        cache: ReadCache,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Batch> {
        if json_projs.is_empty() {
            return Ok(self
                .multi_get(ts, ids, Projection::Columns { def, columns }, cache, res)?
                .into_batch()
                .expect("a projected read"));
        }
        let mut fetch: Vec<ColumnId> = columns.to_vec();
        let mut sources: Vec<usize> = Vec::with_capacity(json_projs.len());
        for jp in json_projs {
            let pos = fetch
                .iter()
                .position(|&c| c == jp.column)
                .unwrap_or_else(|| {
                    fetch.push(jp.column);
                    fetch.len() - 1
                });
            sources.push(pos);
        }
        let mut batch = self
            .multi_get(
                ts,
                ids,
                Projection::Columns {
                    def,
                    columns: &fetch,
                },
                cache,
                res,
            )?
            .into_batch()
            .expect("a projected read");
        let n = batch.row_ids.len();
        let mut extra: Vec<rizzdb_core::Column> = json_projs
            .iter()
            .map(|jp| rizzdb_core::Column::with_capacity(jp.target_type, n))
            .collect();
        for ((jp, &src), out_col) in json_projs.iter().zip(&sources).zip(&mut extra) {
            let col = &batch.columns[src];
            for r in 0..n {
                let v = col.get(r);
                let extracted = jp.eval(&v)?;
                out_col.push(&extracted);
            }
        }
        batch.columns.truncate(columns.len());
        batch.columns.extend(extra);
        Ok(batch)
    }

    /// A chunked scan in `RowId` order described by `req`.
    ///
    /// # Errors
    ///
    /// `UnknownColumnName`, `TypeMismatch`, `Unsupported` at open; read errors from `next_chunk`.
    fn scan<'a>(
        &'a self,
        ts: Timestamp,
        req: ScanRequest<'a, '_>,
    ) -> Result<Box<dyn ChunkedRead + 'a>>;

    /// Whole-table column scan without borrowing `self` or `def` (used by background index
    /// backfills across steps).
    ///
    /// # Errors
    ///
    /// As [`TableReader::scan`]; `Unsupported` on storages without background backfill scans.
    fn scan_columns_owned(
        &self,
        _ts: Timestamp,
        _def: &TableDef,
        _columns: &[ColumnId],
    ) -> Result<Box<dyn ChunkedRead + Send>> {
        Err(Error::Unsupported {
            message: "a kept read of columns of this storage".to_owned(),
        })
    }

    /// The row holding `prefix` in ordered index `index` visible at `ts`, optionally decoding
    /// only the requested column `slots` from storage.
    ///
    /// # Errors
    ///
    /// As [`TableReader::get`]; `SnapshotTooOld` or `UnknownIndex`.
    fn index_get(
        &self,
        ts: Timestamp,
        index: IndexId,
        prefix: &Key,
        slots: Option<&[usize]>,
    ) -> Result<Option<(RowId, Row)>> {
        let _ = slots;
        let Some(id) = self.index_probe(ts, index, prefix)? else {
            return Ok(None);
        };
        Ok(self.get(ts, id)?.map(|row| (id, row)))
    }

    /// Resolves the owner of each tuple prefix in `prefixes` in ordered index `index` visible at
    /// `ts`, writing results into `out` (`out.len() == prefixes.len()`), without reading rows.
    /// Default: `UnknownIndex`.
    ///
    /// # Errors
    ///
    /// As [`TableReader::get`]; `UnknownIndex` for an index the table does not hold.
    fn index_probes(
        &self,
        ts: Timestamp,
        index: IndexId,
        prefixes: &[Key],
        out: &mut [Option<RowId>],
    ) -> Result<()> {
        let _ = (ts, prefixes, out);
        Err(Error::UnknownIndex { index })
    }

    /// One chunk of ordered index `index`'s entries in `range` visible at `ts`, in `dir` order,
    /// resuming strictly past `resume` (`None`: from the range's start/end). Default:
    /// `UnknownIndex`.
    ///
    /// # Errors
    ///
    /// As [`TableReader::index_probes`].
    fn index_entries(
        &self,
        ts: Timestamp,
        index: IndexId,
        range: &KeyRange,
        resume: Option<&Key>,
        dir: ScanDir,
        max: usize,
    ) -> Result<IndexChunk> {
        let _ = (ts, range, resume, dir, max);
        Err(Error::UnknownIndex { index })
    }

    /// Counts visible entries of ordered index `index` in `range` at `ts`, excluding any
    /// `RowId` present in `shadowed`. Default: walks [`TableReader::index_entries`] in chunks.
    ///
    /// # Errors
    ///
    /// As [`TableReader::index_entries`].
    fn index_entries_count(
        &self,
        ts: Timestamp,
        index: IndexId,
        range: &KeyRange,
        shadowed: Option<&rizzdb_core::FxSet<RowId>>,
        res: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<u64> {
        let mut count = 0u64;
        let mut after: Option<Key> = None;
        loop {
            res.check_cancel()?;
            let chunk =
                self.index_entries(ts, index, range, after.as_ref(), ScanDir::Forward, 4096)?;
            for (_, id) in &chunk.entries {
                if shadowed.is_none_or(|s| !s.contains(id)) {
                    count += 1;
                }
            }
            if !chunk.more {
                break;
            }
            after = chunk.last;
        }
        Ok(count)
    }

    /// A chunked read of the rows whose entry in ordered index `index` lies in a non-empty
    /// `range`, in index order (`Fetched` is in index order, not `RowId` order).
    ///
    /// # Errors
    ///
    /// `UnknownColumnName`, `UnknownIndex`, or read errors from `next_chunk`.
    fn index_range<'a>(
        &'a self,
        ts: Timestamp,
        index: IndexId,
        range: &'a KeyRange,
        projection: Projection<'a>,
        res: Option<&rizzdb_core::ctx::SharedResources>,
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        let _ = (ts, range, projection, res);
        Err(Error::UnknownIndex { index })
    }

    /// Metadata estimate without I/O (`None` when the storage cannot tell). Default: `None`.
    fn estimate(&self, req: EstimateRequest<'_>) -> Option<u64> {
        let _ = req;
        None
    }
}

impl dyn TableReader + '_ {
    /// Zero-allocation single-prefix convenience wrapper around [`TableReader::index_probes`].
    ///
    /// # Errors
    ///
    /// As [`TableReader::index_probes`].
    #[inline]
    pub fn index_probe(
        &self,
        ts: Timestamp,
        index: IndexId,
        prefix: &Key,
    ) -> Result<Option<RowId>> {
        let mut out = [None];
        self.index_probes(ts, index, std::slice::from_ref(prefix), &mut out)?;
        Ok(out[0])
    }
}

/// Extension convenience for concrete `TableReader` types (tests and callers).
pub trait TableReaderExt: TableReader {
    /// Zero-allocation single-prefix convenience wrapper around [`TableReader::index_probes`].
    ///
    /// # Errors
    ///
    /// As [`TableReader::index_probes`].
    #[inline]
    fn index_probe(&self, ts: Timestamp, index: IndexId, prefix: &Key) -> Result<Option<RowId>> {
        let mut out = [None];
        self.index_probes(ts, index, std::slice::from_ref(prefix), &mut out)?;
        Ok(out[0])
    }
}

impl<T: TableReader + ?Sized> TableReaderExt for T {}

/// One chunk of a [`TableReader::scan`] at most `max` chains long: whole rows after `after`,
/// `resume_after` the last chain examined when chains may remain.
///
/// # Errors
///
/// As [`ChunkedRead::next_chunk`].
pub fn scan_chunk(
    reader: &dyn TableReader,
    ts: Timestamp,
    after: Option<RowId>,
    max: usize,
) -> Result<RowChunk> {
    let range = RowIdRange { after, until: None };
    let chunk = reader.scan(ts, ScanRequest::rows(range))?.next_chunk(max)?;
    Ok(RowChunk {
        rows: chunk.fetched.into_rows(),
        resume_after: if chunk.more {
            chunk.examined_through
        } else {
            None
        },
    })
}

impl Fetched {
    /// The rows of a `Projection::Rows` or `Projection::FilteredRows` read.
    ///
    /// # Panics
    ///
    /// On a projected read's batch.
    pub fn into_rows(self) -> Vec<(RowId, Timestamp, Row)> {
        match self {
            Fetched::Rows(rows) => rows,
            Fetched::Columns(_) => panic!("into_rows of a projected read"),
        }
    }

    /// The batch of a `Projection::Columns` read (`None` for whole rows).
    pub fn into_batch(self) -> Option<Batch> {
        match self {
            Fetched::Columns(batch) => Some(batch),
            Fetched::Rows(_) => None,
        }
    }

    /// The number of rows.
    pub fn len(&self) -> usize {
        match self {
            Fetched::Rows(rows) => rows.len(),
            Fetched::Columns(batch) => batch.row_ids.len(),
        }
    }

    /// Whether there are no rows.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Every row visible at `ts`, in `RowId` order, read in chunks of at most `batch` row chains per
/// lock hold.
///
/// # Errors
///
/// The first error of a chunk read.
pub fn read_all(
    reader: &dyn TableReader,
    ts: Timestamp,
    batch: usize,
) -> Result<Vec<(RowId, Row)>> {
    let mut cursor = reader.scan(ts, ScanRequest::rows(RowIdRange::all()))?;
    let mut rows = Vec::new();
    loop {
        let chunk = cursor.next_chunk(batch)?;
        if let Fetched::Rows(r) = chunk.fetched {
            rows.extend(r.into_iter().map(|(id, _, row)| (id, row)));
        }
        if !chunk.more {
            return Ok(rows);
        }
    }
}

/// One chunk of [`TableReader::index_entries`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IndexChunk {
    /// Visible entries and their rows, in entry order.
    pub entries: Vec<(Key, RowId)>,
    /// The last entry walked (the next chunk's `resume`); `None` if none was.
    pub last: Option<Key>,
    /// Whether entries may follow (the walk stopped at `max`).
    pub more: bool,
}

/// The write side of one table. `apply` runs only in the publish step (commit section) and in
/// recovery's replay, in ascending `commit_ts`.
pub trait ApplySink: Send + Sync {
    /// Allocates the next `RowId.sequence`; a sequence is never reused (invariant 4).
    fn allocate_sequence(&self) -> u64;

    /// **Test only:** advances the next allocated `RowId.sequence` to at least `min_next`.
    #[cfg(feature = "testing")]
    fn advance_sequence(&self, min_next: u64) {
        let _ = min_next;
    }

    /// Whether updates and deletes are applied; when they are not, `Txn::update` and
    /// `Txn::delete` fail with `Error::Unsupported` at operation time.
    fn supports_updates(&self) -> bool;

    /// Admission check of a commit that writes this table, run before the commit mutex is taken.
    ///
    /// # Errors
    ///
    /// Why the commit cannot proceed (`StorageCorrupted`, `Io`, `WriteStalled`).
    fn admit_write(&self) -> Result<()> {
        Ok(())
    }

    /// Applies the table's mutations of the commit at `commit_ts`, in commit order, and
    /// advances `applied_through` to `commit_ts`.
    fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]);

    /// The last commit applied (0 before any; after `end_replay`, the replay's `visible_ts`).
    fn applied_through(&self) -> Timestamp;

    /// `def` holds from `ts` on (DDL publish, drained section; replay; ADR-0020).
    fn schema_changed(&self, def: &TableDef, ts: Timestamp) {
        let _ = (def, ts);
    }

    /// Whether a sequence was ever allocated (O(1) emptiness check for immediate empty-table
    /// index creation). Default: `true`.
    fn sequence_allocated(&self) -> bool {
        true
    }

    /// Whether this storage holds ordered indexes ([`ApplySink::index_added`] succeeds).
    fn supports_ordered_indexes(&self) -> bool {
        false
    }

    /// Ordered index `def` over this table exists from `ts` on (docs/internals/indexes-and-segments.md).
    ///
    /// # Errors
    ///
    /// `Unsupported` for a storage without ordered indexes.
    fn index_added(&self, def: &IndexDef, table: &TableDef, ts: Timestamp) -> Result<()> {
        let _ = (table, ts);
        Err(Error::Unsupported {
            message: format!("ordered index {:?} on this table's storage", def.name),
        })
    }

    /// Ordered index `index` no longer exists from `ts` on (docs/internals/indexes-and-segments.md).
    fn index_dropped(&self, index: IndexId, ts: Timestamp) {
        let _ = (index, ts);
    }

    /// Ordered index `index`'s tree holds every row's entry (docs/internals/indexes-and-segments.md).
    fn index_backfilled(&self, index: IndexId) {
        let _ = index;
    }

    /// Backfills ordered index `index` for an in-memory storage outside the commit section
    /// (`ADR-0003`), resolving any out-of-row blobs before inserting index entries.
    fn backfill_index(&self, index: IndexId) -> Result<()> {
        let _ = index;
        Ok(())
    }

    /// Whether ordered index `index`'s tree is `Backfilled` (docs/internals/indexes-and-segments.md).
    fn index_is_backfilled(&self, index: IndexId) -> bool {
        let _ = index;
        true
    }

    /// Sets ordered index `index`'s completion flag with snapshot floor `since` (docs/internals/indexes-and-segments.md
    /// decision 4).
    fn set_index_complete_at(&self, index: IndexId, since: Timestamp) {
        let _ = (index, since);
    }

    /// Sets ordered index `index`'s completion flag with floor [`Timestamp::ZERO`].
    fn set_index_complete(&self, index: IndexId) {
        self.set_index_complete_at(index, Timestamp::ZERO);
    }

    /// Returns `Some(since)` once ordered index `index`'s completion flag is set.
    fn index_complete_since(&self, index: IndexId) -> Option<Timestamp> {
        let _ = index;
        Some(Timestamp::ZERO)
    }

    /// Whether ordered index `index`'s completion flag is set.
    fn index_complete(&self, index: IndexId) -> bool {
        self.index_complete_since(index).is_some()
    }
}

/// The table's manifest component (docs/internals/storage-and-wal.md).
pub trait DurableComponent: Send + Sync {
    /// The manifest entry this table is durable as; `None` before its first checkpoint.
    fn component(&self) -> Option<TableComponent>;

    /// Whether the next checkpoint must write files even if no mutation was applied.
    fn needs_write(&self) -> bool;

    /// Commit section, O(1) or O(memtable freeze), no I/O: captures a checkpoint at `ts`.
    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket;

    /// Outside every engine lock (may do I/O): writes the component's files for `ticket`.
    ///
    /// # Errors
    ///
    /// I/O errors and `CheckpointCorrupted`.
    fn write_checkpoint(
        &self,
        ticket: &CheckpointTicket,
        pin_ts: Timestamp,
        files: &mut ComponentFiles<'_>,
    ) -> Result<ComponentEdit>;

    /// After the manifest naming `entry` is durable: adopt it.
    fn installed(&self, entry: &TableComponent);

    /// A checkpoint captured at `c` is installed. Default: nothing.
    fn checkpoint_installed(&self, c: Timestamp) {
        let _ = c;
    }

    /// Recovery: replay ended at `visible_ts`, preserving versions at or above `prune_horizon`
    /// (`prune_horizon <= visible_ts`) so lagging derived indexes can still read `ts - 1`
    /// pre-images if a crash occurs between table persistence and derived-index persistence.
    fn end_replay_at(&self, visible_ts: Timestamp, prune_horizon: Timestamp);

    /// Recovery: replay ended at `visible_ts` and versions below `visible_ts` may be pruned.
    fn end_replay(&self, visible_ts: Timestamp) {
        self.end_replay_at(visible_ts, visible_ts);
    }
}

/// Version GC of one table (docs/internals/mvcc-and-transactions.md, ADR-0017).
pub trait Gc: Send + Sync {
    /// One incremental GC step at `horizon`.
    fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep;

    /// ADR-0017 retained bytes between `version` and `conflict` (`version <= conflict`).
    fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64;

    /// Encoded bytes of the latest version of every live row.
    fn live_bytes(&self) -> u64;

    /// Values of `column` among the retained versions at `horizon` for a prefix of `rows`.
    ///
    /// # Errors
    ///
    /// As [`TableReader::get`].
    fn retained_values(
        &self,
        horizon: Timestamp,
        column: ColumnId,
        default: &Value,
        rows: &[RowId],
        max: usize,
    ) -> Result<RetainedBatch>;

    /// Appends all `.blb` file ids currently referenced by live or retained versions (`ADR-0089`).
    fn collect_live_blob_ids(&self, _out: &mut rizzdb_core::FxSet<FileId>) {}
}

/// Test and measurement probes (docs/internals/storage-and-wal.md).
#[doc(hidden)]
pub trait TableProbe: Send + Sync {
    /// Number of versions held (tests and measurements; O(1)).
    fn version_count(&self) -> usize;

    /// Number of keys in the primary-key index (tests and measurements; O(1)).
    fn key_count(&self) -> usize;

    /// Latest committed version of every live row (unpinned, unit tests only).
    ///
    /// # Errors
    ///
    /// The first error of a chunk read.
    #[cfg(feature = "testing")]
    fn latest(&self) -> Result<Vec<(RowId, Timestamp, Row)>> {
        Err(Error::Unsupported {
            message: "TableProbe::latest on this table".into(),
        })
    }

    /// Whether row `id` has a version committed after `ts` (`None` if unsupported).
    fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> {
        let _ = (id, ts);
        None
    }

    /// Whether any row that held `key` has a version committed after `ts` (`None` if unsupported).
    fn key_changed_after(&self, key: &Key, ts: Timestamp) -> Option<bool> {
        let _ = (key, ts);
        None
    }

    /// The LSM authority behind the engine's `lsm_*` test and measurement wrappers.
    fn lsm(&self) -> Option<&LsmAuthority> {
        None
    }

    /// How often the engine called `ApplySink::apply` and `schema_changed`.
    #[cfg(feature = "testing")]
    fn sink_calls(&self) -> Option<SinkCalls> {
        None
    }
}

/// [`TableProbe::sink_calls`]: calls of the write side since the table was built.
#[cfg(feature = "testing")]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SinkCalls {
    /// `ApplySink::apply` calls.
    pub applies: u64,
    /// `ApplySink::schema_changed` calls.
    pub schema_changes: u64,
}

/// A backfill's sorted entries (entry key, owner), as a merge yields them.
pub type BackfillEntries = Box<dyn Iterator<Item = Result<(Box<[u8]>, u64)>> + Send>;

/// [`TableProbe::latest`] of a table whose reads are `reader`: every live row's latest version
/// at `applied_through`, in chunks of [`WORK_BOUND`].
///
/// # Errors
///
/// The first error of a chunk read.
#[cfg(feature = "testing")]
pub fn latest_rows(
    reader: &dyn TableReader,
    applied_through: Timestamp,
) -> Result<Vec<(RowId, Timestamp, Row)>> {
    let mut cursor = reader.scan(applied_through, ScanRequest::rows(RowIdRange::all()))?;
    let mut rows = Vec::new();
    loop {
        let chunk = cursor.next_chunk(WORK_BOUND)?;
        if let Fetched::Rows(r) = chunk.fetched {
            rows.extend(r);
        }
        if !chunk.more {
            return Ok(rows);
        }
    }
}

/// **Tests:** the coverage of one implementation, `[lower, applied_through]`.
#[cfg(feature = "testing")]
pub fn coverage_of<T: TableReader + ApplySink + ?Sized>(a: &T) -> rizzdb_core::SnapshotInterval {
    let upper = a.applied_through();
    rizzdb_core::SnapshotInterval {
        lower: a.lower(),
        upper,
    }
}
