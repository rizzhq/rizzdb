//! The types every table storage shares (ADR 0013, 0024): the applied mutation, the checkpoint
//! ticket and files, the retained values of an index prune, and the full-state durability
//! helpers of the reference and columnar tables. The traits themselves are in `table.rs`
//! ([`crate::TableReader`], [`crate::ApplySink`], [`crate::DurableComponent`], [`crate::Gc`]).
//! They replace `Authority`, the single trait of ADR 0013.

use std::collections::BTreeSet;

use nexdb_core::{ColumnId, Result, RowId, TableDef, Timestamp, Value};

use crate::table::TableReader;
use nexdb_log::components::{TableFileHeader, TableFileWriter};
use nexdb_log::files::FileId;
pub use nexdb_log::manifest::{ComponentEdit, FullStateEntry, TableComponent};
use nexdb_log::{Checkpointer, RowMutation, Vfs};

use crate::locks::{WORK_BOUND, rank};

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
    /// [`crate::DurableComponent::needs_write`]: the checkpoint must write the table's files.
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
/// keep-set, [`crate::Gc::retained_values`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetainedValues {
    /// The distinct values of the column among the retained versions that are rows.
    pub values: BTreeSet<Value>,
    /// The column's value in the latest version (`None`: a tombstone).
    pub latest: Option<Value>,
    /// The only retained version is the one visible at the horizon.
    pub settled: bool,
}

/// What [`crate::Gc::retained_values`] found for a prefix of the requested rows.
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

/// The cost of one row in [`crate::Gc::retained_values`]: `len` retained versions walked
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
