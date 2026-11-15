//! The types every table storage shares (ADR 0013, 0024): the applied mutation, the checkpoint
//! ticket and files, the retained values of an index prune, and the full-state durability
//! helpers of the reference and columnar tables. The traits themselves are in `table.rs`
//! ([`crate::TableReader`], [`crate::ApplySink`], [`crate::DurableComponent`], [`crate::Gc`]).
//!
//! **Transitional (Phase 21 items 1a–1b):** [`Authority`], the single trait of ADR 0013, is
//! still implemented by the LSM table only; blanket implementations give it the table traits.
//! Item 1b moves the LSM table onto them and deletes this trait.

use std::collections::BTreeSet;

use nexdb_core::{
    ColumnId, KeyRange, Result, Row, RowChunk, RowId, SnapshotInterval, TableDef, Timestamp, Value,
};

use crate::table::{ApplySink, DurableComponent, Gc, TableProbe, TableReader};
use nexdb_log::components::{TableFileHeader, TableFileWriter};
use nexdb_log::files::FileId;
pub use nexdb_log::manifest::{ComponentEdit, FullStateEntry, TableComponent};
use nexdb_log::{Checkpointer, RowMutation, Vfs};

use crate::locks::{WORK_BOUND, rank};
use crate::store::PruneStep;

/// One mutation as applied, with what the engine knows about the version it supersedes
/// (Phase 13a spec, "Authority trait").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Applied<'a> {
    /// The mutation.
    pub mutation: &'a RowMutation,
    /// `None` for an insert; for an update or delete, the superseded version's encoded length
    /// (`row_len`) and its primary key. Exact: first-committer-wins guarantees the version the
    /// transaction read at `read_ts` is the one it supersedes (computed in `Txn::prepare`).
    pub prev: Option<Prev<'a>>,
}

impl<'a> Applied<'a> {
    /// An insert (no superseded version).
    pub fn insert(mutation: &'a RowMutation) -> Self {
        Self {
            mutation,
            prev: None,
        }
    }
}

/// The version an update or delete supersedes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prev<'a> {
    /// Its encoded length (`row_len`).
    pub len: u32,
    /// Its primary key.
    pub key: &'a Value,
}

/// What a checkpoint captured for one table in the commit section (no I/O).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointTicket {
    /// The checkpoint timestamp `C` (= `visible_ts` at the capture).
    pub ts: Timestamp,
    /// The table's next row sequence at `C` (`durable.meta().tables[t].next_sequence`).
    pub next_sequence: u64,
    /// A mutation was applied after the component's `replay_from`, or
    /// [`Authority::needs_write`]: the checkpoint must write the table's files.
    pub dirty: bool,
    /// Opaque to the engine; the authority's own capture identity (full-state authorities:
    /// 0; 13b: the frozen memtable).
    pub token: u64,
    /// The component's active memtable holds commits at or below `C` that only the WAL has
    /// (Phase 13b work item 9: a checkpoint does not force the flush of a small LSM memtable).
    /// The checkpoint must not raise its `replay_from` to `C`: a clean ticket is carried
    /// forward unchanged, and a dirty one's `write_checkpoint` returns an edit that keeps it.
    /// Full-state authorities: always `false`.
    pub keeps_wal: bool,
}

/// Id allocation through the manifest mutex for a component writer, and the record of the
/// files it created (retired by the engine if the checkpoint fails). Also runs the test-only
/// checkpoint hook before every chunk read.
pub struct ComponentFiles<'a> {
    manifest: &'a std::sync::Mutex<Checkpointer>,
    vfs: &'a dyn Vfs,
    created: Vec<FileId>,
    max_buffered: usize,
    before_read: Option<&'a (dyn Fn() + 'a)>,
}

impl std::fmt::Debug for ComponentFiles<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComponentFiles")
            .field("created", &self.created)
            .field("max_buffered", &self.max_buffered)
            .finish_non_exhaustive()
    }
}

/// Locks the manifest mutex (rank 6). Debug builds assert that no commit, store or authority
/// lock is held (review 13a-8: an `allocate` may write a lease-extension manifest).
pub(crate) fn lock_manifest(
    manifest: &std::sync::Mutex<Checkpointer>,
) -> (
    std::sync::MutexGuard<'_, Checkpointer>,
    crate::locks::RankGuard,
) {
    crate::locks::assert_not_held(
        &[rank::COMMIT, rank::STORE, rank::AUTHORITY],
        "manifest mutex taken",
    );
    let rank = crate::locks::ranked(rank::MANIFEST);
    let guard = manifest
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (guard, rank)
}

impl<'a> ComponentFiles<'a> {
    /// Files of one checkpoint, allocated from `manifest`'s checkpointer, written to `vfs`;
    /// `before_read` runs before every chunk read.
    pub(crate) fn new(
        manifest: &'a std::sync::Mutex<Checkpointer>,
        vfs: &'a dyn Vfs,
        before_read: Option<&'a (dyn Fn() + 'a)>,
    ) -> Self {
        Self {
            manifest,
            vfs,
            created: Vec::new(),
            max_buffered: 0,
            before_read,
        }
    }

    /// The next file id (a short hold of the manifest mutex; may write a lease-extension
    /// manifest). Never call it with a store or authority lock held (asserted in debug
    /// builds). The id is recorded as created by this checkpoint.
    ///
    /// # Errors
    ///
    /// The lease extension's error.
    pub fn allocate(&mut self) -> Result<FileId> {
        let (mut checkpointer, _rank) = lock_manifest(self.manifest);
        let id = checkpointer.allocate()?;
        self.created.push(id);
        Ok(id)
    }

    /// The manifest mutex, for an LSM authority's flushes inside `write_checkpoint` (Phase 13b):
    /// they allocate and install through it themselves, so their runs are never recorded as
    /// this checkpoint's files (review of 13b item 1, finding 3).
    pub(crate) fn manifest(&self) -> &'a std::sync::Mutex<Checkpointer> {
        self.manifest
    }

    /// The file system the component files are written to.
    pub fn vfs(&self) -> &dyn Vfs {
        self.vfs
    }

    /// Runs before every chunk read of a component writer (the test-only checkpoint hook,
    /// which may commit and run GC; no engine lock but the checkpoint-run mutex is held).
    pub fn before_read(&self) {
        if let Some(hook) = self.before_read {
            hook();
        }
    }

    /// Records a writer's largest buffer (`CheckpointStats::max_buffered`).
    pub fn note_buffered(&mut self, bytes: usize) {
        self.max_buffered = self.max_buffered.max(bytes);
    }

    /// The ids allocated through these files, in allocation order.
    pub(crate) fn created(&self) -> &[FileId] {
        &self.created
    }

    /// The largest buffer noted.
    pub(crate) fn max_buffered(&self) -> usize {
        self.max_buffered
    }
}

/// The durability state every full-state authority keeps (Phase 13a spec, "Dirty
/// tracking"): its installed component and the timestamp of the last applied mutation. The
/// component cell is a mutex of rank 7 held O(1) (read by the capture in the commit section,
/// replaced by `installed` under the manifest mutex); not a publication protocol, so plain
/// `std` types also under loom.
#[derive(Debug, Default)]
pub(crate) struct FullStateDurability {
    component: std::sync::Mutex<Option<TableComponent>>,
    /// `commit_ts` of the last `apply` with a non-empty slice (0: none since open).
    last_mutation_ts: std::sync::atomic::AtomicU64,
}

impl FullStateDurability {
    /// The state of an authority whose last installed component is `component` (`None`: a
    /// table without a manifest entry).
    pub(crate) fn new(component: Option<TableComponent>) -> Self {
        Self {
            component: std::sync::Mutex::new(component),
            last_mutation_ts: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn cell(
        &self,
    ) -> (
        std::sync::MutexGuard<'_, Option<TableComponent>>,
        crate::locks::RankGuard,
    ) {
        let rank = crate::locks::ranked(rank::AUTHORITY);
        let guard = self
            .component
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard, rank)
    }

    /// Called by `apply` with a non-empty slice (inside the commit section).
    pub(crate) fn note_mutation(&self, commit_ts: Timestamp) {
        self.last_mutation_ts
            .store(commit_ts.get(), std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn component(&self) -> Option<TableComponent> {
        self.cell().0.clone()
    }

    /// No entry, or a full-state entry without a file (review 13a-2; since the P0 upgrade was
    /// removed in Phase 19 no recovered entry lacks one, but the entry type keeps the case).
    pub(crate) fn needs_write(&self) -> bool {
        Self::entry_needs_write(self.cell().0.as_ref())
    }

    fn entry_needs_write(entry: Option<&TableComponent>) -> bool {
        matches!(
            entry,
            None | Some(TableComponent::FullState(FullStateEntry { file: None, .. }))
        )
    }

    /// O(1), no I/O (commit section): `dirty = needs_write || last_mutation_ts >
    /// replay_from`. Exact for `ts`: `apply` runs only in the commit section, which the
    /// caller holds.
    pub(crate) fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket {
        let (cell, _rank) = self.cell();
        let last = self
            .last_mutation_ts
            .load(std::sync::atomic::Ordering::Relaxed);
        let dirty = Self::entry_needs_write(cell.as_ref())
            || cell.as_ref().is_some_and(|c| last > c.replay_from().get());
        CheckpointTicket {
            ts,
            next_sequence,
            dirty,
            token: 0,
            keeps_wal: false,
        }
    }

    pub(crate) fn installed(&self, entry: &TableComponent) {
        *self.cell().0 = Some(entry.clone());
    }
}

/// The full-state `write_checkpoint` of the reference and columnar test authorities: one
/// `.tbl` file with the rows visible at `pin_ts`, read in chunks of `batch` row chains (one
/// authority hold each, outside the commit section; the checkpoint's maintenance pin keeps
/// them readable). The id is allocated before any read, so no authority lock is held then.
pub(crate) fn write_full_state(
    authority: &(impl TableReader + ?Sized),
    def: &TableDef,
    created_at: Timestamp,
    ticket: &CheckpointTicket,
    pin_ts: Timestamp,
    batch: usize,
    files: &mut ComponentFiles<'_>,
) -> Result<ComponentEdit> {
    debug_assert_eq!(pin_ts, ticket.ts, "rows are read at the checkpoint's pin");
    let id = files.allocate()?;
    let mut writer = TableFileWriter::new(
        files.vfs(),
        id,
        TableFileHeader {
            table: def.id,
            created_at,
            written_at: ticket.ts,
            next_sequence: ticket.next_sequence,
        },
    )?;
    writer.push_all(|after| {
        files.before_read();
        authority.scan_chunk(pin_ts, after, batch)
    })?;
    files.note_buffered(writer.max_buffered());
    let file = writer.finish()?;
    Ok(ComponentEdit::Replace(TableComponent::FullState(
        FullStateEntry {
            table: def.id,
            replay_from: ticket.ts,
            next_sequence: ticket.next_sequence,
            file: Some(file),
        },
    )))
}

/// `Unsupported` for a chunk of no row chains: its `resume_after` would be `None`, which
/// means the end of the table (code review of Phase 13b item 8, M2).
pub(crate) fn check_chunk_max(max: usize) -> Result<()> {
    if max == 0 {
        return Err(nexdb_core::Error::Unsupported {
            message: "scan_chunk with max 0".to_owned(),
        });
    }
    Ok(())
}

/// The values one column takes among a row's retained versions at a horizon (an index
/// keep-set, [`Authority::retained_values`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedValues {
    /// The distinct values of the column among the retained versions that are rows.
    pub values: BTreeSet<Value>,
    /// The column's value in the latest version (`None`: a tombstone).
    pub latest: Option<Value>,
    /// The only retained version is the one visible at the horizon.
    pub settled: bool,
}

/// What [`Authority::retained_values`] found for a prefix of the requested rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedBatch {
    /// The `applied_through` the values reflect.
    pub applied_through: Timestamp,
    /// The authority's prune point at the capture (its coverage lower bound): chains may be
    /// shortened up to it, so the values are never interpreted below it (Phase 11 spec,
    /// "Per-row prune at `H`").
    pub pruned_at: Timestamp,
    /// The length of the examined prefix of the requested rows (at least 1 if any were
    /// requested); the caller continues after it.
    pub examined: usize,
    /// Per examined row the authority still holds: its values, or `None` if its retained chain
    /// was too long to walk in the hold.
    pub rows: Vec<(RowId, Option<RetainedValues>)>,
}

/// The cost of one row in [`Authority::retained_values`]: `len` retained versions walked
/// (at least 1). `None`: the row ends the prefix (it is not the first and would exceed
/// `max`). A first row longer than [`WORK_BOUND`] costs 1 and is reported as not walked.
pub(crate) fn retained_cost(examined: usize, work: usize, len: usize, max: usize) -> Option<usize> {
    let cost = len.max(1);
    if examined > 0 && work.saturating_add(cost) > max {
        None
    } else if len > WORK_BOUND {
        Some(1)
    } else {
        Some(cost)
    }
}

/// Asserts (debug builds) that the commit section does not read an authority (Phase 10 spec).
pub(crate) fn assert_outside_commit_section() {
    debug_assert!(
        !crate::locks::in_commit_section(),
        "engine bug: the commit section read an authority"
    );
}

/// A columnar scan (Phase 15, ADR 0013 amendment): the rows visible at its snapshot as batches
/// of the requested columns, filtered, in `RowId` order. Holds no engine lock between calls.
pub trait ColumnScan {
    /// The next chunk: examines at most `max` row sequences (13b's chunk rule) and returns the
    /// passing visible rows among them; an empty batch with `more == true` is legal (callers
    /// loop until `more` is false).
    ///
    /// # Errors
    ///
    /// A read error (`StorageCorrupted`, `Io`) or `SnapshotTooOld`.
    fn next_chunk(&mut self, max: usize) -> Result<ColumnChunk>;
}

/// One chunk of a [`ColumnScan`].
#[derive(Debug)]
pub struct ColumnChunk {
    /// The rows: their `RowId`s and the requested columns.
    pub batch: nexdb_core::Batch,
    /// Whether rows may follow.
    pub more: bool,
}

/// The default [`TableReader::column_scan`]: `scan_chunk` then projection and filtering.
pub(crate) struct ChunkedColumnScan<'a, A: TableReader + ?Sized> {
    authority: &'a A,
    ts: Timestamp,
    /// Phase 16: the reader's definition, for stored rows of older shapes (`Row::slot`).
    def: TableDef,
    columns: Vec<ColumnId>,
    filter: Option<nexdb_core::ValueRange>,
    after: Option<RowId>,
    done: bool,
}

impl<'a, A: TableReader + ?Sized> ChunkedColumnScan<'a, A> {
    /// A scan of `columns` of `def` at `ts` through `authority`'s `scan_chunk`.
    pub(crate) fn new(
        authority: &'a A,
        ts: Timestamp,
        def: &TableDef,
        columns: &[ColumnId],
        filter: Option<&nexdb_core::ValueRange>,
    ) -> Self {
        Self {
            authority,
            ts,
            def: def.clone(),
            columns: columns.to_vec(),
            filter: filter.cloned(),
            after: None,
            done: false,
        }
    }
}

impl<A: TableReader + ?Sized> ColumnScan for ChunkedColumnScan<'_, A> {
    fn next_chunk(&mut self, max: usize) -> Result<ColumnChunk> {
        check_chunk_max(max)?;
        let mut out: Vec<nexdb_core::Column> = self
            .columns
            .iter()
            .map(|c| nexdb_core::Column::empty(self.def.columns[c.index()].data_type))
            .collect();
        let mut row_ids = Vec::new();
        if !self.done {
            let chunk = self.authority.scan_chunk(self.ts, self.after, max)?;
            for (id, _, row) in &chunk.rows {
                if let Some(f) = &self.filter
                    && !f.matches(row.slot(&self.def, f.column))
                {
                    continue;
                }
                row_ids.push(*id);
                for (col, c) in out.iter_mut().zip(&self.columns) {
                    col.push(row.slot(&self.def, *c));
                }
            }
            self.after = chunk.resume_after;
            self.done = chunk.resume_after.is_none();
        }
        Ok(ColumnChunk {
            batch: nexdb_core::Batch {
                row_ids,
                columns: out,
            },
            more: !self.done,
        })
    }
}

/// Checks a columnar scan's arguments against the table: column ids exist, the filter's type
/// matches its column (`TypeMismatch`). Returns the column positions.
pub(crate) fn column_scan_args(
    def: &TableDef,
    columns: &[ColumnId],
    filter: Option<&nexdb_core::ValueRange>,
) -> Result<Vec<usize>> {
    let positions = columns
        .iter()
        .map(|c| {
            (c.index() < def.columns.len()).then_some(c.index()).ok_or(
                nexdb_core::Error::UnknownColumnName {
                    name: format!("column {}", c.index()),
                },
            )
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(f) = filter {
        let t = def
            .columns
            .get(f.column.index())
            .ok_or(nexdb_core::Error::UnknownColumnName {
                name: format!("column {}", f.column.index()),
            })?
            .data_type;
        f.validate(t)?;
    }
    Ok(positions)
}

/// One table's authoritative rows (ADR 0013), in its Phase 10 shape. **Transitional:** only
/// the LSM table implements it in Phase 21 items 1a–1b (see the module documentation).
///
/// **Reads are fallible** (Phase 13b, item 1): `get`, `get_by_key`, `key_owner`, `scan_chunk`,
/// `scan`, `scan_key_range`, `retained_values` and `latest` return `Result`. An LSM authority
/// reads run files and fails with `Error::Io` or `Error::StorageCorrupted`; the reference and
/// columnar authorities never fail. A read error never poisons the engine: callers propagate it
/// (a `Txn` read after its read guard's leave check, so an excluded pin still reports
/// `SnapshotTooOld` first), count it as a failed build attempt, end an index prune pass at it,
/// or fail the checkpoint with it.
pub trait Authority: Send + Sync {
    /// `[lower, applied_through]`; `lower` never above the GC horizon (ADR 0017).
    fn coverage(&self) -> SnapshotInterval;

    /// Phase 16 (ADR 0020): `def` is the table's definition from the next timestamp on; called
    /// inside the commit section (the DDL's `before_publish`), before that timestamp becomes
    /// visible. Infallible and `O(slots)`. Default: nothing (the reference authority stores
    /// rows of any slot count). `ts` is the DDL's commit timestamp.
    fn schema_changed(&self, _def: &TableDef, _ts: Timestamp) {}

    /// Phase 16: a checkpoint captured at `c` is installed (its system file holds the catalog
    /// through `c`). Default: nothing.
    fn checkpoint_installed(&self, _c: Timestamp) {}
    /// Allocates the next `RowId.sequence`; a sequence is never reused (invariant 4).
    fn allocate_sequence(&self) -> u64;
    /// Whether the authority applies updates and deletes; when it does not, `Txn::update` and
    /// `Txn::delete` fail with `Error::Unsupported` at operation time.
    fn supports_updates(&self) -> bool;
    /// The admission check of a commit that writes this table, run by `Txn::commit`'s
    /// `prepare` before the commit mutex is taken (Phase 13b spec, "Fallible reads and
    /// errors", review 13b-19): an error fails the commit with nothing written and nothing
    /// poisoned. The LSM authority fails fast with `StorageCorrupted` once a tree of the table
    /// is corrupt (13b item 6). Default: always admitted.
    ///
    /// # Errors
    ///
    /// Why the commit cannot proceed (`StorageCorrupted`, `Io`, `WriteStalled`).
    fn admit_write(&self) -> Result<()> {
        Ok(())
    }
    /// Applies one table's mutations of a commit (possibly none), in commit order, and
    /// advances `applied_through` to `commit_ts`. Infallible. Each mutation carries the
    /// superseded version's length and key ([`Applied::prev`]).
    fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]);
    /// The row `id` visible at a covered snapshot `ts`.
    ///
    /// # Errors
    ///
    /// A storage read failed (`Io`, `StorageCorrupted`); see the trait documentation.
    fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>>;
    /// The row holding `key` visible at a covered snapshot `ts`.
    ///
    /// # Errors
    ///
    /// As [`Authority::get`]; an LSM authority also returns `SnapshotTooOld` for a reader
    /// whose versions a compaction dropped (Phase 13b spec, "Read paths").
    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Result<Option<(RowId, Row)>>;
    /// The row holding `key` visible at covered snapshot `ts` (uniqueness at insert time,
    /// without cloning the row).
    ///
    /// # Errors
    ///
    /// As [`Authority::get`].
    fn key_owner(&self, ts: Timestamp, key: &Value) -> Result<Option<RowId>>;
    /// Walks at most `max` row chains after `after` (in `RowId` order) under one lock hold
    /// (`max` items: callers pass at most `work_batch`, ADR 0019) and returns the rows visible
    /// at covered snapshot `ts`; `resume_after` is the last chain walked when `max` chains were
    /// walked, `None` at the end of the table.
    ///
    /// # Errors
    ///
    /// `Unsupported` for `max == 0`; as [`Authority::get`] otherwise.
    fn scan_chunk(&self, ts: Timestamp, after: Option<RowId>, max: usize) -> Result<RowChunk>;
    /// Rows visible at a covered snapshot `ts` with key in a non-empty `range`, in key order.
    /// Chunked internally: at most the authority's batch of keys walked per hold, resumed
    /// after the last key.
    ///
    /// # Errors
    ///
    /// As [`Authority::get`].
    fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Result<Vec<(RowId, Row)>>;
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

    /// A columnar scan of the rows visible at `ts` (Phase 15); the LSM authority merges
    /// column-format runs.
    ///
    /// # Errors
    ///
    /// `UnknownColumnName`, `TypeMismatch` (the filter against its column), or a read error.
    fn column_scan<'a>(
        &'a self,
        ts: Timestamp,
        def: &TableDef,
        columns: &[ColumnId],
        filter: Option<&nexdb_core::ValueRange>,
    ) -> Result<Box<dyn ColumnScan + 'a>>;

    /// The values of `column` among the retained versions at `horizon` (the version visible at
    /// `horizon` and all newer ones) of a prefix of `rows`, with the `applied_through` they
    /// reflect, under one lock hold. For per-row index prunes (Phase 10 spec, "Incremental
    /// representation prunes"). Work: the versions walked, at least 1 per row; the prefix
    /// ends before the row that would take the work above `max`, but always contains the
    /// first row. A row whose retained chain is longer than [`WORK_BOUND`] is not walked
    /// (`None`, 1 item): the caller leaves it alone. Rows the authority no longer holds are
    /// omitted from [`RetainedBatch::rows`] (1 item each). No row is cloned (review of items
    /// 6b–10, finding 5).
    ///
    /// # Errors
    ///
    /// As [`Authority::get`].
    fn retained_values(
        &self,
        horizon: Timestamp,
        column: ColumnId,
        default: &Value,
        rows: &[RowId],
        max: usize,
    ) -> Result<RetainedBatch>;

    // Durability (Phase 13a spec, "Authority trait"; ADR 0013).

    /// The manifest entry this authority is durable as (its last installed component);
    /// `None` for a table created after the current manifest (no entry yet).
    fn component(&self) -> Option<TableComponent>;
    /// Whether the next checkpoint must write files even if no mutation was applied: no
    /// entry, or an entry without a file (no recovered entry lacks one since Phase 19).
    fn needs_write(&self) -> bool;
    /// Commit section, O(1), no I/O: a checkpoint at `ts` (= `visible_ts`). `dirty`: a
    /// mutation was applied after `component().replay_from`, or [`Authority::needs_write`].
    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket;
    /// Outside every engine lock (may do I/O): writes the component's files for the ticket,
    /// reading rows at `pin_ts` (the checkpoint's maintenance pin, `= ticket.ts`) in chunks of
    /// `work_batch`; returns the edit the checkpoint's install applies to the **current**
    /// manifest entry of the table. Not called for a clean ticket (the engine carries the
    /// entry forward with `ComponentEdit::RaiseReplayFrom`). Ids come from
    /// [`ComponentFiles::allocate`], never with an authority lock held.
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
    /// Recovery: the replay of the records above `component().replay_from` ended at
    /// `visible_ts` (Phase 13a spec, "Recovery v2", step 4); coverage becomes `[visible_ts,
    /// visible_ts]` (ADR 0006: only latest versions are needed). Records replayed into the
    /// authority are applied with [`Authority::apply`] (only those touching its table, so
    /// `applied_through` may lag `visible_ts` until this call).
    fn end_replay(&self, visible_ts: Timestamp);

    /// Number of versions held (tests and measurements; an O(1) counter).
    fn version_count(&self) -> usize;
    /// Number of keys in the key index (tests and measurements; O(1)).
    fn key_count(&self) -> usize;
    /// P0's `changed_after`: whether row `id` has a version committed after `ts`; `None` if
    /// the authority cannot answer it. Kept for the debug cross-check of the recent-change
    /// table (ADR 0017), removed when the reference stops being production code (Phase 13).
    fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> {
        let _ = (id, ts);
        None
    }
    /// P0's `key_changed_after`: whether any row that held `key` has a version committed after
    /// `ts`; `None` if the authority cannot answer it. As [`Authority::changed_after`].
    fn key_changed_after(&self, key: &Value, ts: Timestamp) -> Option<bool> {
        let _ = (key, ts);
        None
    }
}

/// Transitional (Phase 21 item 1a): an [`Authority`] is a [`TableReader`].
impl<A: Authority> TableReader for A {
    fn lower(&self) -> Timestamp {
        Authority::coverage(self).lower
    }
    fn get(&self, ts: Timestamp, id: RowId) -> Result<Option<Row>> {
        Authority::get(self, ts, id)
    }
    fn get_by_key(&self, ts: Timestamp, key: &Value) -> Result<Option<(RowId, Row)>> {
        Authority::get_by_key(self, ts, key)
    }
    fn key_owner(&self, ts: Timestamp, key: &Value) -> Result<Option<RowId>> {
        Authority::key_owner(self, ts, key)
    }
    fn scan_chunk(&self, ts: Timestamp, after: Option<RowId>, max: usize) -> Result<RowChunk> {
        Authority::scan_chunk(self, ts, after, max)
    }
    fn scan_key_range(&self, ts: Timestamp, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        Authority::scan_key_range(self, ts, range)
    }
    fn column_scan<'a>(
        &'a self,
        ts: Timestamp,
        def: &TableDef,
        columns: &[ColumnId],
        filter: Option<&nexdb_core::ValueRange>,
    ) -> Result<Box<dyn ColumnScan + 'a>> {
        Authority::column_scan(self, ts, def, columns, filter)
    }
}

/// Transitional (Phase 21 item 1a): an [`Authority`] is an [`ApplySink`].
impl<A: Authority> ApplySink for A {
    fn allocate_sequence(&self) -> u64 {
        Authority::allocate_sequence(self)
    }
    fn supports_updates(&self) -> bool {
        Authority::supports_updates(self)
    }
    fn admit_write(&self) -> Result<()> {
        Authority::admit_write(self)
    }
    fn apply(&self, commit_ts: Timestamp, mutations: &[Applied<'_>]) {
        Authority::apply(self, commit_ts, mutations);
    }
    fn applied_through(&self) -> Timestamp {
        Authority::coverage(self).upper
    }
    fn schema_changed(&self, def: &TableDef, ts: Timestamp) {
        Authority::schema_changed(self, def, ts);
    }
}

/// Transitional (Phase 21 item 1a): an [`Authority`] is a [`DurableComponent`].
impl<A: Authority> DurableComponent for A {
    fn component(&self) -> Option<TableComponent> {
        Authority::component(self)
    }
    fn needs_write(&self) -> bool {
        Authority::needs_write(self)
    }
    fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket {
        Authority::begin_checkpoint(self, ts, next_sequence)
    }
    fn write_checkpoint(
        &self,
        ticket: &CheckpointTicket,
        pin_ts: Timestamp,
        files: &mut ComponentFiles<'_>,
    ) -> Result<ComponentEdit> {
        Authority::write_checkpoint(self, ticket, pin_ts, files)
    }
    fn installed(&self, entry: &TableComponent) {
        Authority::installed(self, entry);
    }
    fn checkpoint_installed(&self, c: Timestamp) {
        Authority::checkpoint_installed(self, c);
    }
    fn end_replay(&self, visible_ts: Timestamp) {
        Authority::end_replay(self, visible_ts);
    }
}

/// Transitional (Phase 21 item 1a): an [`Authority`] is a [`Gc`].
impl<A: Authority> Gc for A {
    fn prune(&self, horizon: Timestamp, max: usize) -> PruneStep {
        Authority::prune(self, horizon, max)
    }
    fn retained_bytes(&self, version: Timestamp, conflict: Timestamp) -> u64 {
        Authority::retained_bytes(self, version, conflict)
    }
    fn live_bytes(&self) -> u64 {
        Authority::live_bytes(self)
    }
    fn retained_values(
        &self,
        horizon: Timestamp,
        column: ColumnId,
        default: &Value,
        rows: &[RowId],
        max: usize,
    ) -> Result<RetainedBatch> {
        Authority::retained_values(self, horizon, column, default, rows, max)
    }
}

/// Transitional (Phase 21 item 1a): an [`Authority`] is a [`TableProbe`].
impl<A: Authority> TableProbe for A {
    fn version_count(&self) -> usize {
        Authority::version_count(self)
    }
    fn key_count(&self) -> usize {
        Authority::key_count(self)
    }
    fn latest(&self) -> Result<Vec<(RowId, Timestamp, Row)>> {
        crate::table::latest_rows(self, Authority::coverage(self).upper)
    }
    fn changed_after(&self, id: RowId, ts: Timestamp) -> Option<bool> {
        Authority::changed_after(self, id, ts)
    }
    fn key_changed_after(&self, key: &Value, ts: Timestamp) -> Option<bool> {
        Authority::key_changed_after(self, key, ts)
    }
}
