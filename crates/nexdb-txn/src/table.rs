//! The table-storage traits (ADR 0024; Phase 21 spec, "Types and interfaces"): the engine
//! reaches a table's authoritative rows through [`TableReader`] (snapshot reads),
//! [`ApplySink`] (the commit apply), [`DurableComponent`] (the manifest component), [`Gc`]
//! (version GC) and the test-only [`TableProbe`], all built from one implementation and held
//! together as one [`Table`].
//!
//! Rules (README invariants 1, 4, 5; ADR 0013 as amended by ADR 0024): a table's storage holds
//! committed data only (transactions overlay their own writes), identifies rows by `RowId`, and
//! answers reads only for snapshots inside its coverage. All methods take `&self`;
//! implementations synchronize internally, and a table lock is never held together with a
//! index lock.
//!
//! Lock-hold invariant (ADR 0019, Phase 10): every read holds the table lock for a bounded
//! number of items (a row chain, or a key's `RowId`); scans are chunked, releasing the lock
//! between chunks. Chunked reads are consistent: the reader's pin keeps `ts` at or above the
//! version horizon, apply never changes versions at or below `ts`, and GC keeps the version
//! visible at any horizon at or below `ts`. The commit section never calls a read method
//! (asserted in debug builds; Phase 10 spec, "Key uniqueness outside the commit section").
//!
//! Reads are fallible (Phase 13b, item 1): an LSM table reads run files and fails with
//! `Error::Io` or `Error::StorageCorrupted`; the reference and columnar tables never fail. A
//! read error never poisons the engine: callers propagate it (a `Txn` read after its read
//! guard's leave check, so an excluded pin still reports `SnapshotTooOld` first), count it as a
//! failed build attempt, end an index prune pass at it, or fail the checkpoint with it.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use nexdb_core::{
    Batch, ColumnId, Error, IndexDef, IndexId, Key, KeyRange, Result, Row, RowChunk, RowId,
    TableDef, TableId, Timestamp, Value, ValueRange,
};

use crate::authority::{
    Applied, CheckpointTicket, ComponentEdit, ComponentFiles, RetainedBatch, TableComponent,
};
use nexdb_log::Checkpointer;
use nexdb_log::files::FileId;
use nexdb_lsm::Tree;

use crate::catalog::PruneStep;
use crate::clock::MonoTime;
use crate::locks::WORK_BOUND;
use crate::lsm::{CompactStep, FlushStep, LsmConfig, LsmStatus, MemMerge, StorageView};

/// Which columns a read returns (ADR 0024 decision 1).
#[derive(Clone, Copy, Debug)]
pub enum Projection<'a> {
    /// Whole stored rows (the caller conforms them to its definition, Phase 16).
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

/// A chunked read at one snapshot. Holds no engine lock between calls (ADR 0019).
pub trait ChunkedRead {
    /// Examines at most `max` **units** (`scan`) or keys (`key_range`) under at most one lock
    /// hold of the table and returns the visible rows among them that pass the filter. A unit
    /// is one row chain examined, or, in a column-primary scan, one group skipped whole by its
    /// zone (Phase 25a, the amended contract). `examined_through` is the last sequence examined
    /// or skipped: it is non-decreasing across calls, at or above every row returned so far,
    /// and below every row a later call returns; a stream overlays own writes up to it. Two
    /// implementations of one read may cut chunks differently: only the concatenated rows and
    /// the final `more = false` are defined. An empty `fetched` with `more == true` is legal.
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
    /// The coverage lower bound: never above the version horizon (ADR 0017); rises in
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
    /// versions a compaction dropped (Phase 13b spec, "Read paths").
    fn get_by_key(&self, ts: Timestamp, key: &Key) -> Result<Option<(RowId, Row)>>;

    /// The owner of `key` visible at `ts` (uniqueness), without the row.
    ///
    /// # Errors
    ///
    /// As [`TableReader::get`].
    fn key_owner(&self, ts: Timestamp, key: &Key) -> Result<Option<RowId>>;

    /// Phase 23 (ADR 0029 decision 3): a row visible at `ts` whose entry of ordered index
    /// `index` starts with `prefix` (a full non-NULL tuple's encoding), if any: the uniqueness
    /// probe. One seek. Default: `Unsupported` (a storage without ordered indexes).
    ///
    /// # Errors
    ///
    /// As [`TableReader::get`]; `Unsupported` without ordered indexes; `UnknownIndex` for an
    /// index the table does not hold.
    fn index_probe(&self, ts: Timestamp, index: IndexId, prefix: &Key) -> Result<Option<RowId>> {
        let _ = (ts, prefix);
        Err(Error::UnknownIndex { index })
    }

    /// Phase 23 (ADR 0029): one chunk of ordered index `index`'s entries in `range` visible at
    /// `ts`, in entry order, after `after` (exclusive; `None`: from the range's start). At most
    /// `max ≥ 1` entries are walked (the work bound; invisible ones count), so a chunk may hold
    /// none while `IndexChunk::more` is set. Default: `UnknownIndex`.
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
        filter: Option<&'a ValueRange>,
    ) -> Result<Box<dyn ChunkedRead + 'a>>;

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
        .scan(ts, range, Projection::Rows, None)?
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
    let mut cursor = reader.scan(ts, RowIdRange::all(), Projection::Rows, None)?;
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

    /// Whether updates and deletes are applied; when they are not, `Txn::update` and
    /// `Txn::delete` fail with `Error::Unsupported` at operation time.
    fn supports_updates(&self) -> bool;

    /// The admission check of a commit that writes this table, run by `Txn::commit`'s
    /// `prepare` before the commit mutex is taken (Phase 13b spec, "Fallible reads and
    /// errors", review 13b-19): an error fails the commit with nothing written and nothing
    /// poisoned. The LSM table fails fast with `StorageCorrupted` once a tree of the table
    /// is corrupt (13b item 6). Default: always admitted.
    ///
    /// # Errors
    ///
    /// Why the commit cannot proceed (`StorageCorrupted`, `Io`, `WriteStalled`).
    fn admit_write(&self) -> Result<()> {
        Ok(())
    }

    /// Applies the table's mutations of the commit at `commit_ts` (in Phase 21 items 1a–3 still
    /// possibly none: every commit reaches every table until item 4a), in commit order, and
    /// advances `applied_through` to `commit_ts`. Infallible; an unwind poisons the engine.
    /// Each mutation carries the superseded version's length and key ([`Applied::prev`]).
    fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]);

    /// The last commit applied (0 before any; after `end_replay`, the replay's `visible_ts`).
    fn applied_through(&self) -> Timestamp;

    /// Phase 16 (ADR 0020): `def` holds from `ts` on (DDL publish, drained section; replay).
    /// Infallible and `O(slots)`. Default: nothing (the reference table stores rows of any slot
    /// count).
    fn schema_changed(&self, def: &TableDef, ts: Timestamp) {
        let _ = (def, ts);
    }

    /// Phase 23: whether a sequence was ever allocated (the test-only empty index create's
    /// O(1) emptiness check; an aborted insert counts, ADR 0019: no scan).
    fn sequence_allocated(&self) -> bool;

    /// Phase 23: whether this storage holds ordered indexes ([`ApplySink::index_added`]
    /// succeeds for an ordered definition). The DDL checks it before its append (review of
    /// items 10–11, M-1). Default: `false`.
    fn supports_ordered_indexes(&self) -> bool {
        false
    }

    /// Phase 23 (ADR 0030 decision 2): ordered index `def` over this table (`table` is the
    /// table's definition at `ts`) exists from `ts` on; every commit after `ts` writes its
    /// entries (`Applied::index`). Called in the DDL's drained section and by replay. Default:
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

    /// Phase 23 (ADR 0030 decision 7): ordered index `index` no longer exists from `ts` on
    /// (its entries stop; reads answer `NotCovered`). Default: nothing.
    fn index_dropped(&self, index: IndexId, ts: Timestamp) {
        let _ = (index, ts);
    }

    /// Phase 23 (ADR 0030 decision 3): ordered index `index`'s **tree** holds every row's
    /// entry: its state becomes `Backfilled`, persisted in the table's manifest entry by the
    /// next install or checkpoint. This is the first of two states the online build sets, at
    /// different points; the other is the commit section's completion flag
    /// ([`ApplySink::set_index_complete`]). The LSM table sets this state itself when
    /// `install_backfill` installs the backfill (build step 4); this method sets it at open for
    /// a `Ready` index (`start_index_builds`) and on the test-only empty create. Default:
    /// nothing (a storage whose indexes are complete when added).
    fn index_backfilled(&self, index: IndexId) {
        let _ = index;
    }

    /// Phase 23 (ADR 0030 decision 3): whether ordered index `index`'s tree is `Backfilled`
    /// ([`ApplySink::index_backfilled`]; read from the manifest entry at open). Read by the
    /// build (`build_advance`): a backfilled tree skips the scan and the install and goes on at
    /// the completion flag (unique) or `IndexReady`, which is how a build that a crash
    /// interrupted after its install resumes. Default: `true` (a storage whose indexes are
    /// complete when added).
    fn index_is_backfilled(&self, index: IndexId) -> bool {
        let _ = index;
        true
    }

    /// Phase 23 (ADR 0030 decision 4): sets ordered index `index`'s **completion flag**, an
    /// in-memory set never persisted. The build sets it in an O(1) hold of the commit section
    /// after the tree is `Backfilled` (its `Flag` step, unique indexes only), so every commit
    /// validated after the hold sees it and every one before is in the snapshot the
    /// validation reads; at open it is set for a `Ready` index (`start_index_builds`), and on
    /// the test-only empty create. It exists beside the tree state because the tree becomes
    /// `Backfilled` in a manifest edit outside the commit section, while commits are
    /// validated inside it: the flag flipped there is the point every commit's uniqueness
    /// probe is ordered against, and `F` bounds what the validation must see. Nothing sets it
    /// for an index the table no longer holds. Default: nothing (a storage whose flag is
    /// always set).
    fn set_index_complete(&self, index: IndexId) {
        let _ = index;
    }

    /// Phase 23 (ADR 0030 decision 4): whether ordered index `index`'s completion flag is set
    /// ([`ApplySink::set_index_complete`]). Read by `Txn`'s write path before a unique index's
    /// probe (a probe taken before the flag never counts as complete) and by `commit`, which
    /// refuses a tuple taken by such a probe once the flag is set (`SchemaChanged`). Default:
    /// `true` (an index created complete).
    fn index_complete(&self, index: IndexId) -> bool {
        let _ = index;
        true
    }
}

/// The table's manifest component (ADR 0018; Phase 13a spec, "Authority trait").
pub trait DurableComponent: Send + Sync {
    /// The manifest entry this table is durable as (its last installed component); `None` for
    /// a table created after the current manifest (no entry yet).
    fn component(&self) -> Option<TableComponent>;

    /// Whether the next checkpoint must write files even if no mutation was applied: no
    /// entry, or an entry without a file (no recovered entry lacks one since Phase 19).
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

    /// Phase 16: a checkpoint captured at `c` is installed (its system file holds the catalog
    /// through `c`). Default: nothing.
    fn checkpoint_installed(&self, c: Timestamp) {
        let _ = c;
    }

    /// Recovery: the replay of the records above `component().replay_from` ended at
    /// `visible_ts` (Phase 13a spec, "Recovery v2", step 4); `lower` and `applied_through`
    /// become `visible_ts` (ADR 0006: only latest versions are needed). Records replayed into
    /// the table are applied with [`ApplySink::apply`] (only those touching it, so
    /// `applied_through` may lag `visible_ts` until this call).
    fn end_replay(&self, visible_ts: Timestamp);
}

/// Version GC of one table (ADR 0006, 0017).
pub trait Gc: Send + Sync {
    /// One GC step at `horizon` (ADR 0006, Phase 10 incremental GC): raises the coverage
    /// lower bound to `horizon`, then processes at most `max` change-list entries at or below
    /// it under one lock hold, reclaiming versions no snapshot at or above `horizon` can see.
    /// `more`: entries at or below `horizon` remain. Steps until `more` is false equal P0's
    /// full prune at `horizon`.
    fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep;

    /// ADR 0017 retained bytes between the horizons (`version <= conflict`): the encoded
    /// sizes of the versions a prune at `conflict` would remove but a prune at `version`
    /// keeps. O(log n).
    fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64;

    /// Encoded bytes of the latest version of every live row (the retention budget's live
    /// data size).
    fn live_bytes(&self) -> u64;

    /// The values of `column` among the retained versions at `horizon` (the version visible at
    /// `horizon` and all newer ones) of a prefix of `rows`, with the `applied_through` they
    /// reflect, under one lock hold. For per-row index prunes (Phase 10 spec, "Incremental
    /// representation prunes"). Work: the versions walked, at least 1 per row; the prefix
    /// ends before the row that would take the work above `max`, but always contains the
    /// first row. A row whose retained chain is longer than [`WORK_BOUND`] is not walked
    /// (`None`, 1 item): the caller leaves it alone. Rows the table no longer holds are
    /// omitted from [`RetainedBatch::rows`] (1 item each). No row is cloned (review of items
    /// 6b–10, finding 5).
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
}

/// Test and measurement probes (ADR 0024 decision 1). `#[doc(hidden)] pub` in every build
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
    /// instead (review finding 3).
    ///
    /// # Errors
    ///
    /// The first error of a chunk read.
    fn latest(&self) -> Result<Vec<(RowId, Timestamp, Row)>>;

    /// P0's `changed_after`: whether row `id` has a version committed after `ts`; `None` if
    /// the table cannot answer it. Kept for the debug cross-check of the recent-change table
    /// (ADR 0017).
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

    /// The LSM test and measurement hooks; LSM tables only.
    fn lsm(&self) -> Option<&dyn LsmProbe> {
        None
    }

    /// How often the engine called the table's `ApplySink::apply` and `schema_changed`
    /// (Phase 21 exit 3, touched-only apply); `None` if the table does not count them.
    fn sink_calls(&self) -> Option<SinkCalls> {
        None
    }
}

/// [`TableProbe::sink_calls`]: calls of the write side since the table was built.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SinkCalls {
    /// `ApplySink::apply` calls.
    pub applies: u64,
    /// `ApplySink::schema_changed` calls.
    pub schema_changes: u64,
}

/// The LSM test and measurement hooks (the `Engine::lsm_*` targets). `#[doc(hidden)] pub`
/// because [`TableProbe::lsm`] returns it; called only through the `Engine::lsm_*` wrappers.
#[doc(hidden)]
pub trait LsmProbe: Send + Sync {
    /// Flushes the oldest frozen memtable to completion and installs it; whether there was
    /// one.
    ///
    /// # Errors
    ///
    /// The flush's errors.
    fn flush_oldest(&self, manifest: &Mutex<Checkpointer>) -> Result<bool>;

    /// Runs one compaction of `tree` to completion; whether one was installed.
    ///
    /// # Errors
    ///
    /// The compaction's errors.
    fn compact(&self, tree: Tree, manifest: &Mutex<Checkpointer>) -> Result<bool>;

    /// Compacts every level-0 run of `tree` into level 1; whether one was installed.
    ///
    /// # Errors
    ///
    /// The compactions' errors; `Unsupported` with uninstalled runs.
    fn compact_level0(&self, tree: Tree, manifest: &Mutex<Checkpointer>) -> Result<bool>;

    /// The table's LSM counters.
    fn status(&self) -> LsmStatus;

    /// Phase 25 (item A0): the row tree's groups by entries, in powers of two (see
    /// `Engine::lsm_group_histogram`).
    ///
    /// # Errors
    ///
    /// A read error of a block.
    fn group_histogram(&self) -> Result<Vec<u64>>;

    /// The row tree's runs in the published root, level 0 first (tests: the directory's
    /// exactness, review of A3–A4 L1).
    fn row_runs(&self) -> Vec<Arc<nexdb_lsm::RunHandle>>;

    /// The table's trees, the row tree first (Phase 23 item 6a).
    fn trees(&self) -> Vec<Tree>;

    /// The run files the published root names.
    fn run_ids(&self) -> BTreeSet<FileId>;

    /// A hook run inside `installed` between the `Version` build and the root swap.
    fn set_install_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>);

    /// A hook run by every flush after its job finished, before its install.
    fn set_flush_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>);
}

/// Phase 23: a backfill's sorted entries (entry key, owner), as a merge yields them.
pub(crate) type BackfillEntries = Box<dyn Iterator<Item = Result<(Box<[u8]>, u64)>> + Send>;

/// The background storage of an LSM table (ADR 0024 decision 1; replaces the engine's typed
/// registry of LSM handles). The methods are the LSM table's inherent methods of the same
/// names, except `freeze`, which takes its timestamp.
pub(crate) trait TableStorage: Send + Sync {
    fn table(&self) -> TableId;
    fn config(&self) -> &LsmConfig;
    fn start_storage(&self);
    fn storage_started(&self) -> bool;
    fn storage_view(&self) -> StorageView;
    /// The table's trees in list order, the row tree first (Phase 23 item 6a).
    fn trees(&self) -> Vec<Tree>;
    /// Level-0 runs of `tree` in the published root.
    fn level0_runs(&self, tree: Tree) -> usize;
    /// Phase 23: bytes of index `index`'s tree above its last level (`None`: no such tree).
    fn index_upper_bytes(&self, index: IndexId) -> Option<u64>;
    /// Phase 23: writes a backfill's sorted entries as runs at `t0` (`LsmAuthority`).
    #[allow(clippy::too_many_arguments)]
    fn backfill_write(
        &self,
        index: IndexId,
        t0: Timestamp,
        entries: &mut dyn Iterator<Item = Result<(Box<[u8]>, u64)>>,
        split: bool,
        manifest: &Mutex<Checkpointer>,
        files: &mut Vec<FileId>,
    ) -> Result<Vec<nexdb_log::manifest::RunRef>>;
    /// Phase 23: merges a backfill's temporary runs.
    fn backfill_merge(
        &self,
        index: IndexId,
        spills: &[nexdb_log::manifest::RunRef],
    ) -> Result<crate::table::BackfillEntries>;
    /// Phase 23: installs a backfill's runs as the index tree's last level.
    fn install_backfill(
        &self,
        index: IndexId,
        t0: Timestamp,
        runs: &[nexdb_log::manifest::RunRef],
        manifest: &Mutex<Checkpointer>,
    ) -> Result<bool>;
    /// Phase 23: retires backfill files.
    fn retire_files(&self, ids: &[FileId]);
    fn corruption(&self) -> Option<nexdb_core::Error>;
    fn task_dead(&self) -> bool;
    fn mark_task_dead(&self);
    /// Phase 26 (spec note 70): after an explicit flushing checkpoint, marks every tree without
    /// traffic idle until its next flush, write or idle push-down from level 0.
    fn mark_explicit_idle(&self);
    /// Freezes a non-empty active memtable at `at` (the caller's drained `visible_ts`, from
    /// `EngineInner::drained_visible_ts`, which asserts the drain: replay would skip a
    /// sequenced, unpublished commit at or below a later freeze point); whether it froze.
    /// Called in a drained commit section.
    fn freeze(&self, at: Timestamp) -> bool;
    fn flush_step(&self, manifest: &Mutex<Checkpointer>, task: bool) -> Result<FlushStep>;
    fn flush_oldest(&self, manifest: &Mutex<Checkpointer>) -> Result<bool>;
    fn flush_retry_at(&self) -> Option<MonoTime>;
    fn compact_step(
        &self,
        tree: Tree,
        manifest: &Mutex<Checkpointer>,
        task: bool,
    ) -> Result<CompactStep>;
    fn compaction_retry_at(&self, tree: Tree) -> Option<MonoTime>;
    fn compact_all(&self, manifest: &Mutex<Checkpointer>) -> Result<()>;
    fn memtable_merge(&self) -> Option<MemMerge>;
    fn install_memtable_merge(&self, merged: MemMerge) -> bool;
    fn spill(&self, manifest: &Mutex<Checkpointer>, allowed: &dyn Fn() -> bool) -> Result<()>;
}

/// [`TableProbe::latest`] of a table whose reads are `reader`: every live row's latest version
/// at `applied_through`, in chunks of [`WORK_BOUND`].
///
/// # Errors
///
/// The first error of a chunk read.
pub(crate) fn latest_rows(
    reader: &dyn TableReader,
    applied_through: Timestamp,
) -> Result<Vec<(RowId, Timestamp, Row)>> {
    let mut cursor = reader.scan(applied_through, RowIdRange::all(), Projection::Rows, None)?;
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

/// One table as the engine holds it (ADR 0024 decision 2): the trait objects, all built from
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
    /// Test and measurement probes.
    pub probe: Arc<dyn TableProbe>,
    /// The background storage of an LSM table.
    pub storage: Option<Arc<dyn TableStorage>>,
    /// Phase 14's last-mutation timestamp: raised (`fetch_max`, Relaxed) by the publish step
    /// for each table a commit mutates and by the engine start after recovery; read by the
    /// checkpoint capture in a drained section, so exact there. A checkpoint raises a persisted
    /// representation only when its table's value is at or below the entry's `replay_from`
    /// (review finding 14-1).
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
    pub fn new<T>(id: TableId, a: Arc<T>, storage: Option<Arc<dyn TableStorage>>) -> Self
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
            storage,
            last_mutation: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The timestamp of the last commit that mutated the table (0: none since the engine
    /// started, or none replayed by its recovery).
    pub fn last_mutation(&self) -> Timestamp {
        Timestamp::new(
            self.last_mutation
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Raises the last-mutation timestamp to `ts` (monotone, `fetch_max`: code review of
    /// Phase 14 item 5a, M1): commits in the publish step, and the engine start after recovery
    /// (the last replayed mutation), which can never lower what a commit stored.
    pub fn note_mutation(&self, ts: Timestamp) {
        self.last_mutation
            .fetch_max(ts.get(), std::sync::atomic::Ordering::Relaxed);
    }
}

/// **Tests:** the coverage of one implementation, `[lower, applied_through]`.
#[cfg(all(test, not(loom)))]
pub(crate) fn coverage_of<T: TableReader + ApplySink + ?Sized>(
    a: &T,
) -> nexdb_core::SnapshotInterval {
    let upper = a.applied_through();
    nexdb_core::SnapshotInterval {
        lower: a.lower(),
        upper,
    }
}
