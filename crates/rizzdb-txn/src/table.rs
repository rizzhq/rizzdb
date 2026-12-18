//! The table-storage traits (ADR-0024): the engine reaches a table's authoritative rows
//! through [`TableReader`] (snapshot reads), [`ApplySink`] (the commit apply),
//! [`DurableComponent`] (the manifest component), [`Gc`] (version GC) and the test-only
//! [`TableProbe`], all built from one implementation and held together as one [`Table`].
//!
//! Rules (README invariants 1, 4, 5; ADR-0013 as amended by ADR-0024): a table's storage holds
//! committed data only (transactions overlay their own writes), identifies rows by `RowId`, and
//! answers reads only for snapshots inside its coverage. All methods take `&self`;
//! implementations synchronize internally, and a table lock is never held together with a
//! index lock.
//!
//! Lock-hold invariant (ADR-0019): every read holds the table lock for a bounded number of
//! items (a row chain, or a key's `RowId`); scans are chunked, releasing the lock between
//! chunks. Chunked reads are consistent: the reader's pin keeps `ts` at or above the version
//! horizon, apply never changes versions at or below `ts`, and GC keeps the version visible at
//! any horizon at or below `ts`. The commit section never calls a read method (asserted in
//! debug builds).
//!
//! Reads are fallible: an LSM table reads run files and fails with `Error::Io` or
//! `Error::StorageCorrupted`; the reference and columnar tables never fail. A read error never
//! poisons the engine: callers propagate it (a `Txn` read after its read guard's leave check,
//! so an excluded pin still reports `SnapshotTooOld` first), count it as a failed build
//! attempt, end an index prune pass at it, or fail the checkpoint with it.

use std::collections::BTreeSet;
use std::sync::Arc;

use rizzdb_core::{
    Batch, ColumnId, Error, IndexDef, IndexId, Key, KeyRange, Result, Row, RowChunk, RowId,
    TableDef, TableId, Timestamp, Value, ValueRange,
};
use rizzdb_log::Checkpointer;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::RunRef;
use rizzdb_lsm::Tree;

use crate::authority::{
    Applied, CheckpointTicket, ComponentEdit, ComponentFiles, RetainedBatch, TableComponent,
};

use crate::catalog::PruneStep;
use crate::clock::MonoTime;
#[cfg(feature = "testing")]
use crate::lsm::InstallHook;
use crate::lsm::{
    CompactStep, FlushStep, LsmAuthority, LsmConfig, LsmStatus, MemMerge, StorageView,
};
#[cfg(feature = "testing")]
use rizzdb_sync::locks::WORK_BOUND;

/// Which columns a read returns (ADR-0024 decision 1).
#[derive(Clone, Copy, Debug)]
pub enum Projection<'a> {
    /// Whole stored rows (the caller conforms them to its definition).
    Rows,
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

/// Rows of one read, in the projection's shape; ascending `RowId` unless stated.
#[derive(Debug)]
pub enum Fetched {
    /// `Projection::Rows`: each visible row with the commit timestamp of its version.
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
    /// [`ChunkedRead::next_chunk`]); a stream overlays own writes up to it. `key_range`:
    /// always `None` (key order).
    pub examined_through: Option<RowId>,
    /// Rows may follow.
    pub more: bool,
}

/// A chunked read at one snapshot. Holds no engine lock between calls (ADR-0019).
pub trait ChunkedRead {
    /// Examines at most `max` **units** (`scan`) or keys (`key_range`) under at most one lock
    /// hold of the table and returns the visible rows among them that pass the filter. A unit
    /// is one row chain examined, or, in a column-primary scan, one group skipped whole by its
    /// zone. `examined_through` is the last sequence examined or skipped: it is non-decreasing
    /// across calls, at or above every row returned so far, and below every row a later call
    /// returns; a stream overlays own writes up to it. Two implementations of one read may cut
    /// chunks differently: only the concatenated rows and the final `more = false` are defined.
    /// An empty `fetched` with `more == true` is legal.
    ///
    /// # Errors
    ///
    /// `Unsupported` for `max == 0`; `Io`, `StorageCorrupted`, `SnapshotTooOld`.
    fn next_chunk(&mut self, max: usize) -> Result<ReadChunk>;
}

/// Snapshot reads of one table (README invariants 1 and 5). Every method reads at a `ts` in
/// the table's coverage; the commit section never calls these methods
/// (`assert_outside_commit_section`).
pub trait TableReader: Send + Sync {
    /// The coverage lower bound: never above the version horizon (ADR-0017); rises in
    /// [`Gc::prune`] and [`DurableComponent::end_replay`].
    fn lower(&self) -> Timestamp;

    /// The row `id` visible at `ts`, whole.
    ///
    /// # Errors
    ///
    /// A storage read failed (`Io`, `StorageCorrupted`); see the module documentation.
    fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>>;

    /// The row holding `key` visible at `ts`.
    ///
    /// # Errors
    ///
    /// As [`TableReader::get`]; an LSM table also returns `SnapshotTooOld` for a reader whose
    /// versions a compaction dropped.
    fn get_by_key(&self, ts: Timestamp, key: &Key) -> Result<Option<(RowId, Row)>>;

    /// Like [`TableReader::get_by_key`], decoding only the requested column `slots` from storage
    /// (avoids allocating unused columns such as wide `Text`/`Bytes` fields).
    ///
    /// # Errors
    ///
    /// As [`TableReader::get_by_key`].
    fn get_by_key_projected(
        &self,
        ts: Timestamp,
        key: &Key,
        slots: &[usize],
    ) -> Result<Option<(RowId, Row)>> {
        let _ = slots;
        self.get_by_key(ts, key)
    }

    /// The owner of `key` visible at `ts` (uniqueness), without the row.
    ///
    /// # Errors
    ///
    /// As [`TableReader::get`].
    fn key_owner(&self, ts: Timestamp, key: &Key) -> Result<Option<RowId>>;

    /// The owner of each key in `keys` visible at `ts`, in `keys` order, without reading the
    /// rows. A storage may batch its key-tree lookups and overlap their I/O.
    ///
    /// # Errors
    ///
    /// As [`TableReader::key_owner`].
    fn key_owners(&self, ts: Timestamp, keys: &[Key]) -> Result<Vec<Option<RowId>>> {
        keys.iter().map(|k| self.key_owner(ts, k)).collect()
    }

    /// A row visible at `ts` whose entry of ordered index `index` starts with `prefix` (a full
    /// non-NULL tuple's encoding), if any: the uniqueness probe (ADR-0029 decision 3). One
    /// seek. Default: `Unsupported` (a storage without ordered indexes).
    ///
    /// # Errors
    ///
    /// As [`TableReader::get`]; `Unsupported` without ordered indexes; `UnknownIndex` for an
    /// index the table does not hold.
    fn index_probe(&self, ts: Timestamp, index: IndexId, prefix: &Key) -> Result<Option<RowId>> {
        let _ = (ts, prefix);
        Err(Error::UnknownIndex { index })
    }

    /// About how many entries of ordered index `index` lie in `range`, from the storage's run
    /// metadata (no I/O, versions and tombstones included, memtables not); `None` when the
    /// storage cannot tell. Default: `None`.
    fn index_entries_estimate(&self, index: IndexId, range: &KeyRange) -> Option<u64> {
        let _ = (index, range);
        None
    }

    /// About how many rows the table holds (its row tree's distinct keys); `None` when the
    /// storage cannot tell. Default: `None`.
    fn rows_estimate(&self) -> Option<u64> {
        None
    }

    /// The row versions the table's memtables hold, which [`TableReader::rows_estimate`] does
    /// not count. Default: 0.
    fn memtable_entries(&self) -> u64 {
        0
    }

    /// One chunk of ordered index `index`'s entries in `range` visible at `ts`, in entry order,
    /// after `after` (exclusive; `None`: from the range's start; ADR-0029). At most `max ≥ 1`
    /// entries are walked (the work bound; invisible ones count), so a chunk may hold none
    /// while `IndexChunk::more` is set. Default: `UnknownIndex`.
    ///
    /// # Errors
    ///
    /// As [`TableReader::index_probe`].
    fn index_entries(
        &self,
        ts: Timestamp,
        index: IndexId,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
    ) -> Result<IndexChunk> {
        let _ = (ts, range, after, max);
        Err(Error::UnknownIndex { index })
    }

    /// Reverse mirror of [`TableReader::index_entries`], walking backwards from
    /// `before` (or `range.upper`) in strictly descending key order. Default: `UnknownIndex`.
    ///
    /// # Errors
    ///
    /// As [`TableReader::index_probe`].
    fn index_entries_rev(
        &self,
        ts: Timestamp,
        index: IndexId,
        range: &KeyRange,
        before: Option<&Key>,
        max: usize,
    ) -> Result<IndexChunk> {
        let _ = (ts, range, before, max);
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
        index: rizzdb_core::IndexId,
        range: &KeyRange,
        shadowed: Option<&std::collections::HashSet<RowId>>,
        res: &dyn rizzdb_core::ctx::Resources,
    ) -> Result<u64> {
        if range.is_empty() {
            return Ok(0);
        }
        let mut count = 0u64;
        let mut after: Option<Key> = None;
        loop {
            res.check_cancel()?;
            let chunk = self.index_entries(ts, index, range, after.as_ref(), 4096)?;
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

    /// One chunk of primary-key entries in `range` visible at `ts`, in ascending key order,
    /// after `after` (exclusive; `None`: from the range's start), without reading rows. At most
    /// `max ≥ 1` keys are walked (tombstones and invisible versions count), so `entries` may be
    /// empty while `more` is set.
    ///
    /// # Errors
    ///
    /// As [`TableReader::key_owner`].
    fn key_entries(
        &self,
        ts: Timestamp,
        range: &KeyRange,
        after: Option<&Key>,
        max: usize,
    ) -> Result<IndexChunk>;

    /// Reverse mirror of [`TableReader::key_entries`], walking backwards from `before`
    /// (exclusive; `None`: from `range.upper`) in strictly descending key order.
    ///
    /// # Errors
    ///
    /// As [`TableReader::key_owner`].
    fn key_entries_rev(
        &self,
        ts: Timestamp,
        range: &KeyRange,
        before: Option<&Key>,
        max: usize,
    ) -> Result<IndexChunk>;

    /// The visible rows among `ids`, which must be strictly ascending (`debug_assert`); ids
    /// with no visible row are omitted. At most the table's work batch of ids per lock hold
    /// (implementations that lock chunk internally); the LSM table reads one root for the
    /// whole call.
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
    ) -> Result<Fetched>;

    /// Like [`TableReader::multi_get`], avoiding inserting newly-read cold blocks into caches
    /// (still serving warm cache hits). Used by bulk DML (`UPDATE`/`DELETE`) touching rows that
    /// are immediately superseded so bulk mutations do not evict hot OLTP working sets.
    ///
    /// # Errors
    ///
    /// As [`TableReader::multi_get`].
    fn multi_get_uncached(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        projection: Projection<'_>,
    ) -> Result<Fetched> {
        self.multi_get(ts, ids, projection)
    }

    /// A chunked scan of `range` in `RowId` order: rows passing `filter` (NULL never matches;
    /// the filter column is read even if not projected). A filter needs
    /// `Projection::Columns` (whose definition reads the filter column of rows of any
    /// shape); with `Projection::Rows` it is `Unsupported`. Column-format LSM runs use the
    /// columnar merge (`colscan`) for `Projection::Columns` over the whole table.
    ///
    /// # Errors
    ///
    /// `UnknownColumnName`, `TypeMismatch` (filter against its column), `Unsupported` (a
    /// filter with whole rows) at once; read errors from `next_chunk`.
    fn scan<'a>(
        &'a self,
        ts: Timestamp,
        range: RowIdRange,
        projection: Projection<'a>,
        filter: &'a [ValueRange],
    ) -> Result<Box<dyn ChunkedRead + 'a>>;

    /// Like [`TableReader::scan`], additionally filtering by `text_filters` (`LIKE` / `NOT LIKE`).
    ///
    /// # Errors
    ///
    /// As [`TableReader::scan`].
    fn scan_filtered<'a>(
        &'a self,
        ts: Timestamp,
        range: RowIdRange,
        projection: Projection<'a>,
        filter: &'a [ValueRange],
        text_filters: &'a [rizzdb_core::TextFilter],
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        if text_filters.is_empty() {
            return self.scan(ts, range, projection, filter);
        }
        Err(rizzdb_core::Error::Unsupported {
            message: "text filter pushdown on this storage".to_owned(),
        })
    }

    /// Like [`TableReader::scan_filtered`], additionally evaluating typed JSON path filters and
    /// projecting typed JSON subcolumns directly from storage (ADR-0049).
    ///
    /// # Errors
    ///
    /// As [`TableReader::scan`].
    #[allow(clippy::too_many_arguments)]
    fn scan_with_json<'a>(
        &'a self,
        ts: Timestamp,
        range: RowIdRange,
        projection: Projection<'a>,
        filter: &'a [ValueRange],
        text_filters: &'a [rizzdb_core::TextFilter],
        json_filters: &'a [rizzdb_core::JsonPathFilter],
        json_projs: &'a [rizzdb_core::JsonPathProj],
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        if json_filters.is_empty() && json_projs.is_empty() {
            return self.scan_filtered(ts, range, projection, filter, text_filters);
        }
        Err(rizzdb_core::Error::Unsupported {
            message: "JSON subcolumn pushdown on this storage".to_owned(),
        })
    }

    /// Scans committed rows visible at `ts` in `RowId` order as [`Fetched::Rows`], optionally
    /// evaluating `filter` ranges on projected slots before decoding non-matching rows.
    ///
    /// # Errors
    ///
    /// As [`TableReader::scan`].
    fn scan_rows_filtered<'a>(
        &'a self,
        ts: Timestamp,
        def: &'a TableDef,
        filter: &'a [ValueRange],
    ) -> Result<Box<dyn ChunkedRead + 'a>> {
        let _ = (def, filter);
        self.scan(ts, RowIdRange::all(), Projection::Rows, &[])
    }

    /// [`TableReader::scan`] of `columns` of the whole table, without a filter, as a read that
    /// borrows nothing: a background task keeps it between its steps (it holds the storage's
    /// files of its moment, no lock).
    ///
    /// # Errors
    ///
    /// As [`TableReader::scan`]; `Unsupported` from a storage that has no such read (one
    /// without index trees, which no build reads).
    fn scan_columns_owned(
        &self,
        _ts: Timestamp,
        _def: &TableDef,
        _columns: &[ColumnId],
    ) -> Result<Box<dyn ChunkedRead + Send>> {
        Err(rizzdb_core::Error::Unsupported {
            message: "a kept read of columns of this storage".to_owned(),
        })
    }

    /// A chunked read of the rows whose primary key is in a non-empty `range`, in key order
    /// (`Fetched` is then in key order, not `RowId` order); `max` of `next_chunk` counts keys
    /// walked.
    ///
    /// # Errors
    ///
    /// `UnknownColumnName` for a projected column the definition does not have; read errors
    /// (an LSM owner without a row: `SnapshotTooOld` or `StorageCorrupted`) from
    /// `next_chunk`.
    fn key_range<'a>(
        &'a self,
        ts: Timestamp,
        range: &'a KeyRange,
        projection: Projection<'a>,
    ) -> Result<Box<dyn ChunkedRead + 'a>>;
}

/// One chunk of a [`TableReader::scan`] at most `max` chains long, as the transitional
/// `scan_chunk` returned it (`Txn::scan_chunk`, the full-state checkpoint writer): whole rows
/// after `after`, `resume_after` the last chain examined when chains may remain.
///
/// # Errors
///
/// As [`ChunkedRead::next_chunk`].
pub(crate) fn scan_chunk(
    reader: &dyn TableReader,
    ts: Timestamp,
    after: Option<RowId>,
    max: usize,
) -> Result<RowChunk> {
    let range = RowIdRange { after, until: None };
    let chunk = reader
        .scan(ts, range, Projection::Rows, &[])?
        .next_chunk(max)?;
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
    /// The rows of a `Projection::Rows` read.
    ///
    /// # Panics
    ///
    /// On a projected read's batch (a caller bug: it asked for columns; review of items 5–8b,
    /// formerly an empty `Vec`).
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

/// Every row visible at `ts`, in `RowId` order, read through `scan(RowIdRange::all(),
/// Projection::Rows, None)` in chunks of at most `batch` row chains per lock hold.
///
/// # Errors
///
/// The first error of a chunk read.
pub(crate) fn read_all(
    reader: &dyn TableReader,
    ts: Timestamp,
    batch: usize,
) -> Result<Vec<(RowId, Row)>> {
    let mut cursor = reader.scan(ts, RowIdRange::all(), Projection::Rows, &[])?;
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
    /// The last entry walked (the next chunk's `after`); `None` if none was.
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

    /// The admission check of a commit that writes this table, run by `Txn::commit`'s
    /// `prepare` before the commit mutex is taken: an error fails the commit with nothing
    /// written and nothing poisoned. The LSM table fails fast with `StorageCorrupted` once a
    /// tree of the table is corrupt. Default: always admitted.
    ///
    /// # Errors
    ///
    /// Why the commit cannot proceed (`StorageCorrupted`, `Io`, `WriteStalled`).
    fn admit_write(&self) -> Result<()> {
        Ok(())
    }

    /// Applies the table's mutations of the commit at `commit_ts`, in commit order, and
    /// advances `applied_through` to `commit_ts`. Infallible; an unwind poisons the engine.
    /// Each mutation carries the superseded version's length and key ([`Applied::prev`]).
    fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]);

    /// The last commit applied (0 before any; after `end_replay`, the replay's `visible_ts`).
    fn applied_through(&self) -> Timestamp;

    /// `def` holds from `ts` on (DDL publish, drained section; replay; ADR-0020).
    /// Infallible and `O(slots)`. Default: nothing (the reference table stores rows of any slot
    /// count).
    fn schema_changed(&self, def: &TableDef, ts: Timestamp) {
        let _ = (def, ts);
    }

    /// Whether a sequence was ever allocated (an O(1) emptiness check for immediate empty-table
    /// index creation; an aborted insert counts, ADR-0019: no scan). Default: `true` (a storage
    /// that cannot tell refuses the empty create).
    fn sequence_allocated(&self) -> bool {
        true
    }

    /// Whether this storage holds ordered indexes ([`ApplySink::index_added`] succeeds for an
    /// ordered definition). The DDL checks it before its append. Default: `false`.
    fn supports_ordered_indexes(&self) -> bool {
        false
    }

    /// Ordered index `def` over this table (`table` is the table's definition at `ts`) exists
    /// from `ts` on (ADR-0030 decision 2); every commit after `ts` writes its entries
    /// (`Applied::index`). Called in the DDL's drained section and by replay. Default:
    /// `Unsupported` (a storage without ordered indexes; the DDL fails before anything is
    /// written).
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

    /// Ordered index `index` no longer exists from `ts` on (ADR-0030 decision 7; its entries
    /// stop; reads answer `NotCovered`). Default: nothing.
    fn index_dropped(&self, index: IndexId, ts: Timestamp) {
        let _ = (index, ts);
    }

    /// Ordered index `index`'s **tree** holds every row's entry (ADR-0030 decision 3): its
    /// state becomes `Backfilled`, persisted in the table's manifest entry by the next install
    /// or checkpoint. This is the first of two states the online build sets, at different
    /// points; the other is the commit section's completion flag
    /// ([`ApplySink::set_index_complete`]). The LSM table sets this state itself when
    /// `install_backfill` installs the backfill (build step 4); this method sets it at open for
    /// a `Ready` index (`start_index_builds`) and on the test-only empty create. Default:
    /// nothing (a storage whose indexes are complete when added).
    fn index_backfilled(&self, index: IndexId) {
        let _ = index;
    }

    /// Whether ordered index `index`'s tree is `Backfilled` (ADR-0030 decision 3;
    /// [`ApplySink::index_backfilled`]; read from the manifest entry at open). Read by the
    /// build (`build_advance`): a backfilled tree skips the scan and the install and goes on at
    /// the completion flag (unique) or `IndexReady`, which is how a build that a crash
    /// interrupted after its install resumes. Default: `true` (a storage whose indexes are
    /// complete when added).
    fn index_is_backfilled(&self, index: IndexId) -> bool {
        let _ = index;
        true
    }

    /// Sets ordered index `index`'s **completion flag** with snapshot floor `since` (ADR-0030
    /// decision 4): transactions with `read_ts >= since` may safely probe the index with exact
    /// snapshot isolation (all backfilled rows stamped at `T0` were already committed at or before
    /// `since`), whereas earlier snapshots (`read_ts < since`) must not probe backfilled entries.
    fn set_index_complete_at(&self, index: IndexId, since: Timestamp) {
        let _ = (index, since);
    }

    /// Sets ordered index `index`'s **completion flag** with floor [`Timestamp::ZERO`] (used for
    /// synchronously built or already-`Ready` indexes).
    fn set_index_complete(&self, index: IndexId) {
        self.set_index_complete_at(index, Timestamp::ZERO);
    }

    /// Returns `Some(since)` once ordered index `index`'s completion flag is set, giving the
    /// minimum `read_ts` at which `index_probe` is MVCC-exact (ADR-0030 decision 4). Default:
    /// `Some(Timestamp::ZERO)` (a storage whose indexes are complete and MVCC-exact from creation).
    fn index_complete_since(&self, index: IndexId) -> Option<Timestamp> {
        let _ = index;
        Some(Timestamp::ZERO)
    }

    /// Whether ordered index `index`'s completion flag is set (ADR-0030 decision 4;
    /// [`ApplySink::set_index_complete`]). Read by `commit`, which refuses a tuple taken by a
    /// pre-complete probe once the flag is set (`SchemaChanged`).
    fn index_complete(&self, index: IndexId) -> bool {
        self.index_complete_since(index).is_some()
    }
}

/// The table's manifest component (ADR-0018).
pub trait DurableComponent: Send + Sync {
    /// The manifest entry this table is durable as (its last installed component); `None` for
    /// a table created after the current manifest (no entry yet).
    fn component(&self) -> Option<TableComponent>;

    /// Whether the next checkpoint must write files even if no mutation was applied: no
    /// entry, or an entry without a file.
    fn needs_write(&self) -> bool;

    /// Commit section, O(1) or O(memtable freeze), no I/O: a checkpoint at `ts`
    /// (= `visible_ts`). `dirty`: a mutation was applied after `component().replay_from`, or
    /// [`DurableComponent::needs_write`].
    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket;

    /// Outside every engine lock (may do I/O): writes the component's files for the ticket,
    /// reading rows at `pin_ts` (the checkpoint's maintenance pin, `= ticket.ts`) in chunks of
    /// `work_batch`; returns the edit the checkpoint's install applies to the **current**
    /// manifest entry of the table. Not called for a clean ticket (the engine carries the
    /// entry forward with `ComponentEdit::RaiseReplayFrom`). Ids come from
    /// [`ComponentFiles::allocate`], never with a table lock held.
    ///
    /// # Errors
    ///
    /// I/O errors and `CheckpointCorrupted` for a broken chunk contract; the files created
    /// are retired by the engine and the previous component stays in force.
    fn write_checkpoint(
        &self,
        ticket: &CheckpointTicket,
        pin_ts: Timestamp,
        files: &mut ComponentFiles<'_>,
    ) -> Result<ComponentEdit>;

    /// After the manifest naming `entry` is durable (manifest mutex held): adopt it; the only
    /// place an installed edit becomes visible in memory. Full-state: O(1).
    fn installed(&self, entry: &TableComponent);

    /// A checkpoint captured at `c` is installed (its system file holds the catalog through
    /// `c`). Default: nothing.
    fn checkpoint_installed(&self, c: Timestamp) {
        let _ = c;
    }

    /// Recovery: the replay of the records above `component().replay_from` ended at
    /// `visible_ts` (step 4); `lower` and `applied_through` become `visible_ts` (ADR-0006:
    /// only latest versions are needed). Records replayed into the table are applied with
    /// [`ApplySink::apply`] (only those touching it, so `applied_through` may lag `visible_ts`
    /// until this call).
    fn end_replay(&self, visible_ts: Timestamp);
}

/// Version GC of one table (ADR-0006, ADR-0017).
pub trait Gc: Send + Sync {
    /// One incremental GC step at `horizon` (ADR-0006): raises the coverage lower bound to
    /// `horizon`, then processes at most `max` change-list entries at or below it under one
    /// lock hold, reclaiming versions no snapshot at or above `horizon` can see. `more`:
    /// entries at or below `horizon` remain. Steps until `more` is false equal P0's full prune
    /// at `horizon`.
    fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep;

    /// ADR-0017 retained bytes between the horizons (`version <= conflict`): the encoded
    /// sizes of the versions a prune at `conflict` would remove but a prune at `version`
    /// keeps. O(log n).
    fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64;

    /// Encoded bytes of the latest version of every live row (the retention budget's live
    /// data size).
    fn live_bytes(&self) -> u64;

    /// The values of `column` among the retained versions at `horizon` (the version visible at
    /// `horizon` and all newer ones) of a prefix of `rows`, with the `applied_through` they
    /// reflect, under one lock hold. Used for incremental per-row index prunes. Work: the
    /// versions walked, at least 1 per row; the prefix ends before the row that would take the
    /// work above `max`, but always contains the first row. A row whose retained chain is
    /// longer than [`WORK_BOUND`](rizzdb_sync::locks::WORK_BOUND) is not walked (`None`, 1
    /// item): the caller leaves it alone. Rows the table no longer holds are omitted from
    /// [`RetainedBatch::rows`] (1 item each). No row is cloned.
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

    /// Appends all `.blb` file ids currently referenced by live or retained versions in this
    /// table (`ADR-0089`).
    fn collect_live_blob_ids(&self, _out: &mut std::collections::HashSet<FileId>) {}
}

/// Test and measurement probes (ADR-0024 decision 1). `#[doc(hidden)] pub` in every build
/// (integration tests and the bench use it; P2 decision log row 9).
#[doc(hidden)]
pub trait TableProbe: Send + Sync {
    /// Number of versions held (tests and measurements; an O(1) counter).
    fn version_count(&self) -> usize;

    /// Number of keys in the key index (tests and measurements; O(1)).
    fn key_count(&self) -> usize;

    /// The latest committed version of every live row with its commit timestamp, in `RowId`
    /// order, read in chunks at `applied_through`. Unpinned: only for a table no commit or GC
    /// step changes meanwhile (unit tests); the engine's `latest_versions` reads from a pin
    /// instead.
    ///
    /// # Errors
    ///
    /// The first error of a chunk read. Default: `Unsupported` (a table that cannot list its
    /// rows).
    #[cfg(feature = "testing")]
    fn latest(&self) -> Result<Vec<(RowId, Timestamp, Row)>> {
        Err(Error::Unsupported {
            message: "TableProbe::latest on this table".into(),
        })
    }

    /// P0's `changed_after`: whether row `id` has a version committed after `ts`; `None` if
    /// the table cannot answer it. Kept for the debug cross-check of the recent-change table
    /// (ADR-0017).
    fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> {
        let _ = (id, ts);
        None
    }

    /// P0's `key_changed_after`: whether any row that held `key` has a version committed after
    /// `ts`; `None` if the table cannot answer it. As [`TableProbe::changed_after`].
    fn key_changed_after(&self, key: &Key, ts: Timestamp) -> Option<bool> {
        let _ = (key, ts);
        None
    }

    /// The LSM table behind the engine's `lsm_*` test and measurement wrappers; LSM tables
    /// only.
    fn lsm(&self) -> Option<&LsmAuthority> {
        None
    }

    /// How often the engine called the table's `ApplySink::apply` and `schema_changed`
    /// (touched-only apply); `None` if the table does not count them.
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
pub(crate) type BackfillEntries = Box<dyn Iterator<Item = Result<(Box<[u8]>, u64)>> + Send>;

/// [`TableProbe::latest`] of a table whose reads are `reader`: every live row's latest version
/// at `applied_through`, in chunks of [`WORK_BOUND`](rizzdb_sync::locks::WORK_BOUND).
///
/// # Errors
///
/// The first error of a chunk read.
#[cfg(feature = "testing")]
pub(crate) fn latest_rows(
    reader: &dyn TableReader,
    applied_through: Timestamp,
) -> Result<Vec<(RowId, Timestamp, Row)>> {
    let mut cursor = reader.scan(applied_through, RowIdRange::all(), Projection::Rows, &[])?;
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

/// One table as the engine holds it (ADR-0024 decision 2): the trait objects, all built from
/// one implementation (or wrapped by the read-fault test wrapper, [`Table::with_faults`]).
pub(crate) struct Table {
    /// The table.
    pub id: TableId,
    /// Snapshot reads.
    pub reader: Arc<dyn TableReader>,
    /// The commit apply.
    pub sink: Arc<dyn ApplySink>,
    /// The manifest component.
    pub durable: Arc<dyn DurableComponent>,
    /// Version GC.
    pub gc: Arc<dyn Gc>,
    /// Test and measurement probes, private to this module (ADR-0024 decision 1 as amended):
    /// reached only through the named delegates of [`Table`].
    probe: Arc<dyn TableProbe>,
    /// The background storage of an LSM table (ADR-0024 decision 1 as amended), private to
    /// this module: reached only through [`Table::storage`], whose [`LsmStorage`] names the
    /// background storage calls the engine makes.
    storage: Option<LsmStorage>,
    /// The table's last-mutation timestamp: raised (`fetch_max`, Relaxed) by the publish step
    /// for each table a commit mutates and by the engine start after recovery; read by the
    /// checkpoint capture in a drained section, so exact there. A checkpoint raises a persisted
    /// representation only when its table's value is at or below the entry's `replay_from`.
    pub last_mutation: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for Table {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Table")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Table {
    /// All trait objects from one implementation, and the table's background storage.
    pub fn new<T>(id: TableId, a: Arc<T>, storage: Option<Arc<LsmAuthority>>) -> Self
    where
        T: TableReader + ApplySink + DurableComponent + Gc + TableProbe + 'static,
    {
        Self {
            id,
            reader: a.clone(),
            sink: a.clone(),
            durable: a.clone(),
            gc: a.clone(),
            probe: a,
            storage: storage.map(LsmStorage),
            last_mutation: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The read-fault test wrapper's table ([`Table::with_faults`]): `wrap` takes the
    /// reader, sink, durable component and GC and returns the one implementation that
    /// replaces all four; the probe (it reads no faults) and the storage are not wrapped.
    #[cfg(feature = "testing")]
    pub(crate) fn with_wrapped<W>(
        self,
        wrap: impl FnOnce(
            Arc<dyn TableReader>,
            Arc<dyn ApplySink>,
            Arc<dyn DurableComponent>,
            Arc<dyn Gc>,
        ) -> Arc<W>,
    ) -> Self
    where
        W: TableReader + ApplySink + DurableComponent + Gc + 'static,
    {
        let wrapped = wrap(self.reader, self.sink, self.durable, self.gc);
        Self {
            id: self.id,
            reader: wrapped.clone(),
            sink: wrapped.clone(),
            durable: wrapped.clone(),
            gc: wrapped,
            probe: self.probe,
            storage: self.storage,
            last_mutation: self.last_mutation,
        }
    }

    /// The table's background storage, if it is an LSM table.
    pub fn storage(&self) -> Option<&LsmStorage> {
        self.storage.as_ref()
    }

    /// [`TableProbe::version_count`] (tests and measurements).
    pub fn version_count(&self) -> usize {
        self.probe.version_count()
    }

    /// [`TableProbe::key_count`] (tests and measurements).
    pub fn key_count(&self) -> usize {
        self.probe.key_count()
    }

    /// [`TableProbe::changed_after`]: the debug cross-check against the reference authority.
    pub fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> {
        self.probe.changed_after(id, ts)
    }

    /// [`TableProbe::key_changed_after`]: the debug cross-check against the reference authority.
    pub fn key_changed_after(&self, key: &Key, ts: Timestamp) -> Option<bool> {
        self.probe.key_changed_after(key, ts)
    }

    /// [`TableProbe::lsm`]: the LSM test and measurement hooks, LSM tables only.
    pub fn lsm(&self) -> Option<LsmHooks<'_>> {
        self.probe.lsm().map(LsmHooks)
    }

    /// [`TableProbe::sink_calls`] (tests of the touched-only apply).
    #[cfg(feature = "testing")]
    pub fn sink_calls(&self) -> Option<SinkCalls> {
        self.probe.sink_calls()
    }

    /// The timestamp of the last commit that mutated the table (0: none since the engine
    /// started, or none replayed by its recovery).
    pub fn last_mutation(&self) -> Timestamp {
        Timestamp::new(
            self.last_mutation
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Raises the last-mutation timestamp to `ts` (monotone, `fetch_max`): commits in the
    /// publish step, and the engine start after recovery (the last replayed mutation), which
    /// can never lower what a commit stored.
    pub fn note_mutation(&self, ts: Timestamp) {
        self.last_mutation
            .fetch_max(ts.get(), std::sync::atomic::Ordering::Relaxed);
    }
}

/// The background storage of an LSM table, as the engine holds it ([`Table::storage`]): the
/// storage task, the stall rules, the checkpoint capture, recovery's spill, the index build's
/// backfill and the `lsm_*` wrappers. Each method forwards to the LSM table's method of the
/// same name; nothing else of the LSM table is reachable through it.
#[derive(Clone)]
pub(crate) struct LsmStorage(Arc<LsmAuthority>);

impl LsmStorage {
    /// The table.
    pub fn table(&self) -> TableId {
        self.0.table()
    }

    /// Applies one batch of a chunked commit (`ADR-0081`).
    pub(crate) fn apply_chunk(
        &self,
        commit_ts: Timestamp,
        mutations: &[Applied<'_>],
        is_final: bool,
    ) {
        self.0.apply_chunk(commit_ts, mutations, is_final);
    }

    /// Whether this LSM table has any frozen memtables awaiting flush.
    pub(crate) fn has_frozen(&self) -> bool {
        !self.0.load().frozen.is_empty()
    }

    /// The table's LSM configuration.
    pub fn config(&self) -> &LsmConfig {
        self.0.config()
    }

    /// The table's trees in list order.
    pub fn trees(&self) -> Vec<Tree> {
        self.0.trees()
    }

    /// The table's trees ordered by L0 compaction pressure (`ADR-0014`).
    pub fn compaction_trees(&self) -> Vec<Tree> {
        self.0.compaction_trees()
    }

    /// Level-0 runs of `tree` in the published root.
    pub fn level0_runs(&self, tree: Tree) -> usize {
        self.0.level0_runs(tree)
    }

    /// What the storage rules read from the published root.
    pub fn storage_view(&self) -> StorageView {
        self.0.storage_view()
    }

    /// Takes the table's new-storage-work mark (a freeze or an install since the storage task's
    /// last step).
    pub fn take_news(&self) -> bool {
        self.0.take_storage_news()
    }

    /// Allows durable flush installs (after recovery's re-persist).
    pub fn start_storage(&self) {
        self.0.start_storage();
    }

    /// Whether durable flush installs are allowed.
    pub fn storage_started(&self) -> bool {
        self.0.storage_started()
    }

    /// Marks the table's storage task dead (a panicking step).
    pub fn mark_task_dead(&self) {
        self.0.mark_task_dead();
    }

    /// Whether the table's storage task panicked.
    pub fn task_dead(&self) -> bool {
        self.0.task_dead()
    }

    /// Freezes the active memtable at `at` if it is non-empty; returns whether it froze.
    pub fn freeze_at(&self, at: Timestamp) -> bool {
        self.0.freeze_at(at)
    }

    /// The idle marks of an explicit checkpoint.
    pub fn mark_explicit_idle(&self) {
        self.0.mark_explicit_idle();
    }

    /// One flush step.
    ///
    /// # Errors
    ///
    /// As the LSM table's `flush_step`.
    pub fn flush_step(
        &self,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        task: bool,
    ) -> Result<FlushStep> {
        self.0.flush_step(manifest, task)
    }

    /// Flushes the oldest frozen memtable to completion; returns whether there was one.
    ///
    /// # Errors
    ///
    /// As the LSM table's `flush_oldest`.
    pub fn flush_oldest(
        &self,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<bool> {
        self.0.flush_oldest(manifest)
    }

    /// When the failed flush may be retried.
    pub fn flush_retry_at(&self) -> Option<MonoTime> {
        self.0.flush_retry_at()
    }

    /// Non-blocking read of [`Self::flush_retry_at`] (`None` while a flush is actively running).
    pub fn try_flush_retry_at(&self) -> Option<MonoTime> {
        self.0.try_flush_retry_at()
    }

    /// Recovery's spill of the frozen memtables, if `allowed`.
    ///
    /// # Errors
    ///
    /// As the LSM table's `spill`.
    pub fn spill(
        &self,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        allowed: &dyn Fn() -> bool,
    ) -> Result<()> {
        self.0.spill(manifest, allowed)
    }

    /// The memtable merge computed from the published root.
    pub fn memtable_merge(&self) -> Option<MemMerge> {
        self.0.memtable_merge()
    }

    /// Installs `merged`; returns whether it was installed.
    pub fn install_memtable_merge(&self, merged: MemMerge) -> bool {
        self.0.install_memtable_merge(merged)
    }

    /// One compaction step of `tree`.
    ///
    /// # Errors
    ///
    /// As the LSM table's `compact_step`.
    pub fn compact_step(
        &self,
        tree: Tree,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        task: bool,
    ) -> Result<CompactStep> {
        self.0.compact_step(tree, manifest, task)
    }

    /// When the failed compaction of `tree` may be retried.
    pub fn compaction_retry_at(&self, tree: Tree) -> Option<MonoTime> {
        self.0.compaction_retry_at(tree)
    }

    /// Non-blocking read of [`Self::compaction_retry_at`] (`None` while `tree` is compacting).
    pub fn try_compaction_retry_at(&self, tree: Tree) -> Option<MonoTime> {
        self.0.try_compaction_retry_at(tree)
    }

    /// Whether `tree` has a compaction job in memory (test hooks).
    #[cfg(feature = "testing")]
    pub fn compaction_in_progress(&self, tree: Tree) -> bool {
        self.0.compaction_in_progress(tree)
    }

    /// Runs `tree`'s compaction job in memory, if any, to its install (the close).
    ///
    /// # Errors
    ///
    /// As the LSM table's `finish_compaction_job`.
    pub fn finish_compaction_job(
        &self,
        tree: Tree,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<()> {
        self.0.finish_compaction_job(tree, manifest)
    }

    /// Rewrites every run of the row tree once.
    ///
    /// # Errors
    ///
    /// As the LSM table's `compact_all`.
    pub fn compact_all(
        &self,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<()> {
        self.0.compact_all(manifest)
    }

    /// The first corruption a read of the table found.
    pub fn corruption(&self) -> Option<Error> {
        self.0.corruption()
    }

    /// Retires `ids` (an index build's runs).
    pub fn retire_files(&self, ids: &[FileId]) {
        self.0.retire_files(ids);
    }

    /// Number of ordered-index trees currently attached to this table.
    pub fn index_tree_count(&self) -> usize {
        self.0.index_tree_count()
    }

    /// The upper bound of the bytes of `index`'s tree.
    pub fn index_upper_bytes(&self, index: IndexId) -> Option<u64> {
        self.0.index_upper_bytes(index)
    }

    /// Writes a backfill's entries to runs of `index`'s tree.
    ///
    /// # Errors
    ///
    /// As the LSM table's `backfill_write`.
    pub fn backfill_write(
        &self,
        index: IndexId,
        t0: Timestamp,
        entries: &mut dyn Iterator<Item = Result<(Box<[u8]>, u64)>>,
        split: bool,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        files: &mut Vec<FileId>,
    ) -> Result<Vec<RunRef>> {
        self.0
            .backfill_write(index, t0, entries, split, manifest, files)
    }

    /// Merges a backfill's spilled runs.
    ///
    /// # Errors
    ///
    /// As the LSM table's `backfill_merge`.
    pub fn backfill_merge(&self, index: IndexId, spills: &[RunRef]) -> Result<BackfillEntries> {
        self.0.backfill_merge(index, spills)
    }

    /// Installs a backfill's runs as `index`'s tree.
    ///
    /// # Errors
    ///
    /// As the LSM table's `install_backfill`.
    pub fn install_backfill(
        &self,
        index: IndexId,
        t0: Timestamp,
        runs: &[RunRef],
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<bool> {
        self.0.install_backfill(index, t0, runs, manifest)
    }

    /// Whether this table can accept direct-run bulk ingestion.
    pub(crate) fn can_bulk_load(&self) -> bool {
        self.0.can_bulk_load()
    }

    /// Returns clean non-overlapping format-2 runs covering `slots` at `ts` when eligible for
    /// direct shredded/dictionary bulk index builds (`ADR-0049`).
    pub(crate) fn clean_column_runs_at(
        &self,
        ts: Timestamp,
        slots: &[usize],
    ) -> Option<Vec<std::sync::Arc<rizzdb_lsm::RunHandle>>> {
        self.0.clean_column_runs_at(ts, slots)
    }

    /// Streams `rows` into sorted deep-level `Tree::Rows` and `Tree::Keys` runs at `load_ts`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bulk_load_write(
        &self,
        def: &TableDef,
        load_ts: Timestamp,
        rows: impl IntoIterator<Item = Result<Row>>,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
        retire_queue: &rizzdb_log::checkpoint::RetireQueue,
        executor: Option<&dyn crate::Executor>,
        max_key_buf_bytes: Option<usize>,
        inline_value_threshold: usize,
        cancel: Option<&dyn Fn() -> Result<()>>,
        files: &mut Vec<FileId>,
        spill_files: &mut Vec<FileId>,
        blob_files: &mut Vec<FileId>,
    ) -> Result<crate::lsm::BulkLoadRuns> {
        self.0.bulk_load_write(
            def,
            load_ts,
            rows,
            manifest,
            retire_queue,
            executor,
            max_key_buf_bytes,
            inline_value_threshold,
            cancel,
            files,
            spill_files,
            blob_files,
        )
    }

    /// Opens bulk-loaded runs into a `Version` and [`rizzdb_log::manifest::LsmEntry`].
    pub(crate) fn open_bulk_runs(
        &self,
        load_ts: Timestamp,
        built: &crate::lsm::BulkLoadRuns,
    ) -> Result<(rizzdb_log::manifest::LsmEntry, rizzdb_lsm::Version)> {
        self.0.open_bulk_runs(load_ts, built)
    }

    /// Atomically reserves row sequences `0..count` for a direct-run bulk load if untouched.
    pub(crate) fn try_claim_bulk_sequence(&self, count: u64) -> bool {
        self.0.try_claim_bulk_sequence(count)
    }

    /// Publishes an installed bulk load into the live LSM authority.
    pub(crate) fn install_bulk_load(
        &self,
        entry: rizzdb_log::manifest::LsmEntry,
        version: rizzdb_lsm::Version,
        load_ts: Timestamp,
        wal_now: u64,
    ) {
        self.0.install_bulk_load(entry, version, load_ts, wal_now);
    }
}

/// The LSM test and measurement hooks of a table ([`Table::lsm`]), as the engine's
/// `lsm_*` wrappers call them. Each method forwards to the LSM table's method of the same
/// name; nothing else of the LSM table is reachable through it.
#[derive(Clone, Copy)]
pub(crate) struct LsmHooks<'a>(&'a LsmAuthority);

impl LsmHooks<'_> {
    /// The table's trees in list order.
    pub fn trees(&self) -> Vec<Tree> {
        self.0.trees()
    }

    /// Flushes the oldest frozen memtable to completion; returns whether there was one.
    ///
    /// # Errors
    ///
    /// As the LSM table's `flush_oldest`.
    pub fn flush_oldest(
        &self,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<bool> {
        self.0.flush_oldest(manifest)
    }

    /// Runs one compaction of `tree` to completion; returns whether one was installed.
    ///
    /// # Errors
    ///
    /// As the LSM table's `compact`.
    pub fn compact(
        &self,
        tree: Tree,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<bool> {
        self.0.compact(tree, manifest)
    }

    /// Compacts level 0 of `tree` into level 1.
    ///
    /// # Errors
    ///
    /// As the LSM table's `compact_level0`.
    pub fn compact_level0(
        &self,
        tree: Tree,
        manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
    ) -> Result<bool> {
        self.0.compact_level0(tree, manifest)
    }

    /// The group-size histogram of the row tree.
    ///
    /// # Errors
    ///
    /// As the LSM table's `group_histogram`.
    pub fn group_histogram(&self) -> Result<Vec<u64>> {
        self.0.group_histogram()
    }

    /// The row tree's runs in the published root, level 0 first.
    pub fn row_runs(&self) -> Vec<Arc<rizzdb_lsm::RunHandle>> {
        self.0.row_runs()
    }

    /// The table's LSM counters.
    pub fn status(&self) -> LsmStatus {
        self.0.status()
    }

    /// The run files the published root names.
    pub fn run_ids(&self) -> BTreeSet<FileId> {
        self.0.run_ids()
    }

    /// Sets the hook run inside `installed` between the `Version` build and the root swap.
    #[cfg(feature = "testing")]
    pub fn set_install_hook(&self, hook: Option<InstallHook>) {
        self.0.set_install_hook(hook);
    }

    /// Sets the hook run by every flush after its job finished.
    #[cfg(feature = "testing")]
    pub fn set_flush_hook(&self, hook: Option<InstallHook>) {
        self.0.set_flush_hook(hook);
    }
}

/// **Tests:** the coverage of one implementation, `[lower, applied_through]`.
#[cfg(all(test, not(loom)))]
pub(crate) fn coverage_of<T: TableReader + ApplySink + ?Sized>(
    a: &T,
) -> rizzdb_core::SnapshotInterval {
    let upper = a.applied_through();
    rizzdb_core::SnapshotInterval {
        lower: a.lower(),
        upper,
    }
}

/// The index code reads a table through [`rizzdb_index::source::RowSource`], one call of the same
/// reader method each.
impl rizzdb_index::source::RowSource for dyn TableReader + '_ {
    type Chunks<'a>
        = ReaderRows<'a>
    where
        Self: 'a;

    type BatchChunks<'a>
        = ReaderBatches<'a>
    where
        Self: 'a;

    fn row(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>> {
        self.get(ts, id)
    }

    fn rows(&self, ts: Timestamp) -> Result<ReaderRows<'_>> {
        Ok(ReaderRows(self.scan(
            ts,
            RowIdRange::all(),
            Projection::Rows,
            &[],
        )?))
    }

    fn rows_projected<'a>(
        &'a self,
        ts: Timestamp,
        def: &'a TableDef,
        columns: &'a [ColumnId],
    ) -> Result<ReaderBatches<'a>> {
        Ok(ReaderBatches(self.scan(
            ts,
            RowIdRange::all(),
            Projection::Columns { def, columns },
            &[],
        )?))
    }

    fn columns(
        &self,
        ts: Timestamp,
        ids: &[RowId],
        def: &TableDef,
        columns: &[ColumnId],
    ) -> Result<Batch> {
        Ok(self
            .multi_get(ts, ids, Projection::Columns { def, columns })?
            .into_batch()
            .expect("a projected read"))
    }
}

/// The reader's full row scan as [`rizzdb_index::source::RowChunks`].
pub struct ReaderRows<'a>(Box<dyn ChunkedRead + 'a>);

impl rizzdb_index::source::RowChunks for ReaderRows<'_> {
    fn next_rows(&mut self, max: usize) -> Result<rizzdb_index::source::RowChunk> {
        let chunk = self.0.next_chunk(max)?;
        Ok(rizzdb_index::source::RowChunk {
            rows: chunk.fetched.into_rows(),
            more: chunk.more,
        })
    }
}

/// The reader's projected column scan as [`rizzdb_index::source::BatchChunks`].
pub struct ReaderBatches<'a>(Box<dyn ChunkedRead + 'a>);

impl rizzdb_index::source::BatchChunks for ReaderBatches<'_> {
    fn next_batch(&mut self, max: usize) -> Result<rizzdb_index::source::BatchChunk> {
        let chunk = self.0.next_chunk(max)?;
        Ok(rizzdb_index::source::BatchChunk {
            batch: chunk
                .fetched
                .into_batch()
                .expect("a projected read gives a batch"),
            more: chunk.more,
        })
    }
}
