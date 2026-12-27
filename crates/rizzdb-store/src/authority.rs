//! The types every table storage shares (ADR-0013, ADR-0024): the applied mutation, the checkpoint
//! ticket and files, the retained values of an index prune (defined with the index code,
//! re-exported here), and the full-state durability
//! helpers of the reference and columnar tables. The traits themselves are in `table.rs`
//! ([`crate::TableReader`], [`crate::ApplySink`], [`crate::DurableComponent`], [`crate::Gc`]).
//! They replace `Authority`, the single trait of ADR-0013.

#[cfg(feature = "testing")]
use rizzdb_core::TableDef;
use rizzdb_core::{ColumnId, Key, Result, Row, Timestamp};

#[cfg(feature = "testing")]
use crate::table::TableReader;
/// The full row image of an `Insert` or `Update` mutation (`None` for `Patch` and `Delete`).
#[inline]
pub fn put_row(m: &rizzdb_log::RowMutation) -> Option<&rizzdb_core::Row> {
    match &m.op {
        rizzdb_log::MutationOp::Put(row) => Some(row),
        rizzdb_log::MutationOp::Patch { .. } | rizzdb_log::MutationOp::Delete => None,
    }
}
#[cfg(feature = "testing")]
use rizzdb_log::components::{TableFileHeader, TableFileWriter};
use rizzdb_log::files::{FileId, FileKind};
pub use rizzdb_log::manifest::{ComponentEdit, FullStateEntry, TableComponent};
use rizzdb_log::{Checkpointer, MutationOp, RowMutation, Vfs};

use rizzdb_sync::locks::{WORK_BOUND, rank};

pub use rizzdb_core::IndexDelta;

/// The values one column takes among a row's retained versions at a horizon (the engine's
/// `Gc::retained_values`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct RetainedValues {
    /// The distinct values of the column among the retained versions that are rows.
    pub values: std::collections::BTreeSet<rizzdb_core::Value>,
    /// The column's value in the latest version (`None`: a tombstone).
    pub latest: Option<rizzdb_core::Value>,
    /// The only retained version is the one visible at the horizon.
    pub settled: bool,
}

/// What the engine's `Gc::retained_values` found for a prefix of the requested rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub struct RetainedBatch {
    /// The `applied_through` the values reflect.
    pub applied_through: Timestamp,
    /// The authority's prune point at the capture (its coverage lower bound): chains may be
    /// shortened up to it, so the values are never interpreted below it.
    pub pruned_at: Timestamp,
    /// The length of the examined prefix of the requested rows (at least 1 if any were
    /// requested); the caller continues after it.
    pub examined: usize,
    /// Per examined row the authority still holds: its values, or `None` if its retained chain
    /// was too long to walk in the hold.
    pub rows: Vec<(rizzdb_core::RowId, Option<RetainedValues>)>,
}

/// One mutation as applied, with what the engine knows about the version it supersedes and
/// its full after-image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Applied<'a> {
    /// The mutation.
    pub mutation: &'a RowMutation,
    /// The full after-image: a put's row, or a patch's resolved image (ADR-0027 decision 2:
    /// built in `prepare`, or in replay from the version the patch supersedes); `None` for a
    /// delete. Storages and representations read rows from here, never from a `Put`.
    pub row: Option<&'a Row>,
    /// `None` for an insert; for an update or delete, the superseded version's encoded length
    /// (`row_len`) and its primary key. Exact: first-committer-wins guarantees the version the
    /// transaction read at `read_ts` is the one it supersedes (computed in `Txn::prepare`).
    pub prev: Option<Prev<'a>>,
    /// The write's changes to its table's ordered indexes (ADR-0029 decision 5), in index-id
    /// order; empty for a table without ordered indexes and for a write that keeps every
    /// indexed tuple.
    pub index: &'a [IndexDelta],
}

impl<'a> Applied<'a> {
    /// An insert (no superseded version).
    pub fn insert(mutation: &'a RowMutation) -> Self {
        Self {
            mutation,
            row: put_row(mutation),
            prev: None,
            index: &[],
        }
    }

    /// `mutation` with its after-image: a put's row, else `image` (a patch's resolved image;
    /// `None` for a delete).
    pub fn new(mutation: &'a RowMutation, image: Option<&'a Row>, prev: Option<Prev<'a>>) -> Self {
        Self {
            mutation,
            row: put_row(mutation).or(image),
            prev,
            index: &[],
        }
    }

    /// The same, with the write's ordered-index deltas.
    #[must_use]
    pub fn with_index(self, index: &'a [IndexDelta]) -> Self {
        Self { index, ..self }
    }

    /// The slots a patch changed (ascending); `None` for a put or a delete ("all slots").
    pub fn changed(&self) -> Option<impl Iterator<Item = ColumnId> + '_> {
        match &self.mutation.op {
            MutationOp::Patch { slots, .. } => Some(slots.iter().map(|(c, _)| *c)),
            MutationOp::Put(_) | MutationOp::Delete => None,
        }
    }
}

/// The version an update or delete supersedes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prev<'a> {
    /// Its encoded length (`row_len`).
    pub len: u32,
    /// Its encoded primary key (ADR-0025), or `None` for a table without a primary key.
    pub key: Option<&'a Key>,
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
    /// Opaque to the engine; the authority's own capture identity (full-state authorities: 0;
    /// LSM: the frozen memtable).
    pub token: u64,
    /// The component's active memtable holds commits at or below `C` that only the WAL has
    /// (a checkpoint does not force the flush of a small LSM memtable).
    pub keeps_wal: bool,
}

/// Id allocation through the manifest mutex for a component writer, and the record of the
/// files it created (retired by the engine if the checkpoint fails). Also runs the test-only
/// checkpoint hook before every chunk read.
#[must_use = "ComponentFiles must be disarmed or consumed after installing or retiring created files"]
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub struct ComponentFiles<'a> {
    manifest: &'a rizzdb_sync::sync::EngineMutex<Checkpointer>,
    vfs: &'a dyn Vfs,
    created: Vec<(FileId, FileKind)>,
    max_buffered: usize,
    before_read: Option<&'a (dyn Fn() + 'a)>,
    bomb: rizzdb_core::DropBomb,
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
/// lock is held (an `allocate` may write a lease-extension manifest).
pub fn lock_manifest(
    manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
) -> (
    rizzdb_sync::sync::EngineMutexGuard<'_, Checkpointer>,
    rizzdb_sync::locks::RankGuard,
) {
    rizzdb_sync::locks::assert_not_held(&[rank::COMMIT, rank::AUTHORITY], "manifest mutex taken");
    let rank = rizzdb_sync::locks::ranked(rank::MANIFEST);
    let guard = manifest
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (guard, rank)
}

/// Attempts to lock the manifest mutex (rank 6) without blocking if another thread holds it
/// across VFS I/O (for best-effort background work such as blob GC).
pub fn try_lock_manifest(
    manifest: &rizzdb_sync::sync::EngineMutex<Checkpointer>,
) -> Option<(
    rizzdb_sync::sync::EngineMutexGuard<'_, Checkpointer>,
    rizzdb_sync::locks::RankGuard,
)> {
    rizzdb_sync::locks::assert_not_held(&[rank::COMMIT, rank::AUTHORITY], "manifest mutex taken");
    let rank = rizzdb_sync::locks::ranked(rank::MANIFEST);
    let guard = manifest.try_lock().ok()?;
    Some((guard, rank))
}

impl<'a> ComponentFiles<'a> {
    /// Files of one checkpoint, allocated from `manifest`'s checkpointer, written to `vfs`;
    /// `before_read` runs before every chunk read.
    pub fn new(
        manifest: &'a rizzdb_sync::sync::EngineMutex<Checkpointer>,
        vfs: &'a dyn Vfs,
        before_read: Option<&'a (dyn Fn() + 'a)>,
    ) -> Self {
        Self {
            manifest,
            vfs,
            created: Vec::new(),
            max_buffered: 0,
            before_read,
            bomb: rizzdb_core::DropBomb::disarmed("ComponentFiles"),
        }
    }

    /// The next file id (a short hold of the manifest mutex; may write a lease-extension
    /// manifest).
    ///
    /// # Errors
    ///
    /// The lease extension's error.
    pub fn allocate(&mut self, kind: FileKind) -> Result<FileId> {
        let (mut checkpointer, _rank) = lock_manifest(self.manifest);
        let id = checkpointer.allocate()?;
        self.created.push((id, kind));
        self.bomb.arm();
        Ok(id)
    }

    /// The manifest mutex, for an LSM authority's flushes inside `write_checkpoint`.
    pub fn manifest(&self) -> &'a rizzdb_sync::sync::EngineMutex<Checkpointer> {
        self.manifest
    }

    /// The file system the component files are written to.
    pub fn vfs(&self) -> &dyn Vfs {
        self.vfs
    }

    /// Runs before every chunk read of a component writer (the test-only checkpoint hook).
    pub fn before_read(&self) {
        if let Some(hook) = self.before_read {
            hook();
        }
    }

    /// Records a writer's largest buffer (`CheckpointStats::max_buffered`).
    pub fn note_buffered(&mut self, bytes: usize) {
        self.max_buffered = self.max_buffered.max(bytes);
    }

    /// The files allocated through these files, in allocation order.
    pub fn created(&self) -> &[(FileId, FileKind)] {
        &self.created
    }

    /// Takes ownership of all allocated files for retirement and disarms the debug drop-bomb.
    pub fn take_created(&mut self) -> Vec<(FileId, FileKind)> {
        self.bomb.disarm();
        std::mem::take(&mut self.created)
    }

    /// Explicitly disarms the debug drop-bomb after the allocated files were installed or retired.
    pub fn disarm(&mut self) {
        self.bomb.disarm();
    }

    /// The largest buffer noted.
    pub fn max_buffered(&self) -> usize {
        self.max_buffered
    }
}

/// The durability state every full-state authority keeps: its installed component and the
/// timestamp of the last applied mutation (test-only reference store).
#[cfg(feature = "testing")]
#[derive(Debug, Default)]
pub struct FullStateDurability {
    component: rizzdb_sync::sync::EngineMutex<Option<TableComponent>>,
    /// `commit_ts` of the last `apply` with a non-empty slice (0: none since open).
    last_mutation_ts: std::sync::atomic::AtomicU64,
}

#[cfg(feature = "testing")]
impl FullStateDurability {
    /// The state of an authority whose last installed component is `component`.
    pub fn new(component: Option<TableComponent>) -> Self {
        Self {
            // lock: rank::AUTHORITY (component cell)
            component: rizzdb_sync::sync::EngineMutex::new(component),
            last_mutation_ts: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn cell(
        &self,
    ) -> (
        rizzdb_sync::sync::EngineMutexGuard<'_, Option<TableComponent>>,
        rizzdb_sync::locks::RankGuard,
    ) {
        let rank = rizzdb_sync::locks::ranked(rank::AUTHORITY);
        let guard = self
            .component
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard, rank)
    }

    /// Called by `apply` with a non-empty slice (inside the commit section).
    pub fn note_mutation(&self, commit_ts: Timestamp) {
        self.last_mutation_ts
            .store(commit_ts.get(), std::sync::atomic::Ordering::Relaxed);
    }

    /// The last installed component, if any.
    pub fn component(&self) -> Option<TableComponent> {
        self.cell().0.clone()
    }

    /// No entry, or a full-state entry without a file.
    pub fn needs_write(&self) -> bool {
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
    pub fn begin_checkpoint(&self, ts: Timestamp, next_sequence: u64) -> CheckpointTicket {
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

    /// Records `entry` as the authority's last installed component.
    pub fn installed(&self, entry: &TableComponent) {
        *self.cell().0 = Some(entry.clone());
    }
}

/// The full-state `write_checkpoint` of the reference and columnar test authorities: one
/// `.tbl` file with the rows visible at `pin_ts`, read in chunks of `batch` row chains (one
/// authority hold each, outside the commit section; the checkpoint's maintenance pin keeps
/// them readable). The id is allocated before any read, so no authority lock is held then.
#[cfg(feature = "testing")]
pub fn write_full_state(
    authority: &dyn TableReader,
    def: &TableDef,
    created_at: Timestamp,
    ticket: &CheckpointTicket,
    pin_ts: Timestamp,
    batch: usize,
    files: &mut ComponentFiles<'_>,
) -> Result<ComponentEdit> {
    debug_assert_eq!(pin_ts, ticket.ts, "rows are read at the checkpoint's pin");
    let id = files.allocate(FileKind::Table)?;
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
    // Fed by one scan cursor (its chunks resume where the last one ended).
    let mut cursor = authority.scan(
        pin_ts,
        crate::table::ScanRequest::rows(crate::table::RowIdRange::all()),
    )?;
    writer.push_all(|_after| {
        files.before_read();
        let chunk = cursor.next_chunk(batch)?;
        Ok(rizzdb_core::RowChunk {
            resume_after: if chunk.more {
                chunk.examined_through
            } else {
                None
            },
            rows: chunk.fetched.into_rows(),
        })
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

/// The cost of one row in [`crate::Gc::retained_values`]: `len` retained versions walked
/// (at least 1). `None`: the row ends the prefix (it is not the first and would exceed
/// `max`). A first row longer than [`WORK_BOUND`] costs 1 and is reported as not walked.
pub fn retained_cost(examined: usize, work: usize, len: usize, max: usize) -> Option<usize> {
    let cost = len.max(1);
    if examined > 0 && work.saturating_add(cost) > max {
        None
    } else if len > WORK_BOUND {
        Some(1)
    } else {
        Some(cost)
    }
}

/// Asserts (debug builds) that the commit section does not read an authority.
pub fn assert_outside_commit_section() {
    debug_assert!(
        !rizzdb_sync::locks::in_commit_section(),
        "engine bug: the commit section read an authority"
    );
}
