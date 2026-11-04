//! The checkpointer and bootstrap (ADR 0002, 0012, 0018; Phase 13a spec, "Checkpointer v2"),
//! checkpoint sources, and the P0 (format 1) checkpoint loader kept for the upgrade.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nexdb_core::{Error, Result, RowChunk, RowId, TableId, Timestamp};

use crate::codec::{Reader, Writer};
use crate::components::{TableFileHeader, TableFileWriter, write_system_file};
use crate::files::{
    FILE_ID_LEASE, FileId, FileKind, FileRef, SmallFileWriter, corrupted, file_name,
    parse_file_name,
};
use crate::history::CatalogHistory;
use crate::manifest::{
    DerivedState, FullStateEntry, ManifestV2, RepKey, SystemEntry, TableComponent,
};
pub use crate::manifest::{
    MANIFEST_MAGIC, Manifest, checkpoint_name, manifest_name, newest_valid_manifest,
    parse_checkpoint_name, parse_manifest_name,
};
use crate::meta::DurableMeta;
use crate::probe::{Phase, PhaseProbe, mark};
use crate::state::DurableState;
use crate::vfs::Vfs;
use crate::wal::{list_segments, segment_holds_data};

/// Checkpoint file magic (last byte = format version).
pub const CHECKPOINT_MAGIC: [u8; 8] = *b"NXCKP\0\0\x01";
/// Loads and validates the checkpoint a manifest names.
pub fn load_checkpoint(vfs: &dyn Vfs, m: &Manifest) -> Result<DurableState> {
    let corrupted = |reason: String| Error::CheckpointCorrupted {
        file: m.checkpoint.clone(),
        reason,
    };
    if !vfs.list()?.contains(&m.checkpoint) {
        return Err(corrupted("checkpoint file missing".to_owned()));
    }
    let data = vfs.open(&m.checkpoint)?.read_all()?;
    if data.len() as u64 != m.checkpoint_len || crc32c::crc32c(&data) != m.checkpoint_crc {
        return Err(corrupted(
            "length or CRC does not match the manifest".to_owned(),
        ));
    }
    let mut r = Reader::new(&data);
    if r.bytes(8).map_err(corrupted)? != CHECKPOINT_MAGIC {
        return Err(corrupted("bad magic".to_owned()));
    }
    let state = DurableState::decode(&mut r).map_err(corrupted)?;
    r.finish().map_err(corrupted)?;
    if state.visible_ts != m.checkpoint_ts {
        return Err(corrupted(format!(
            "state at {}, manifest says {}",
            state.visible_ts, m.checkpoint_ts
        )));
    }
    Ok(state)
}

/// Rows for a checkpoint, read in bounded chunks (Phase 10 spec, "Checkpoints from a pinned
/// snapshot"): the engine reads them from a maintenance pin, recovery and tests from a
/// [`DurableState`].
pub trait CheckpointSource {
    /// Rows of `table` at the header's `visible_ts` after `after`, in `RowId` order.
    fn next_chunk(&mut self, table: TableId, after: Option<RowId>) -> Result<RowChunk>;
}

/// Rows per chunk when a [`DurableState`] is the source.
pub const STATE_CHUNK_ROWS: usize = 1024;

/// A [`DurableState`] as a checkpoint source, at most `max_rows` rows per chunk.
#[derive(Debug)]
pub struct StateSource<'a> {
    state: &'a DurableState,
    max_rows: usize,
}

impl<'a> StateSource<'a> {
    /// A source of `state` in chunks of [`STATE_CHUNK_ROWS`] rows.
    pub fn new(state: &'a DurableState) -> Self {
        Self::with_chunk_rows(state, STATE_CHUNK_ROWS)
    }

    /// A source of `state` in chunks of `max_rows` rows (at least 1).
    pub fn with_chunk_rows(state: &'a DurableState, max_rows: usize) -> Self {
        Self {
            state,
            max_rows: max_rows.max(1),
        }
    }
}

impl CheckpointSource for StateSource<'_> {
    fn next_chunk(&mut self, table: TableId, after: Option<RowId>) -> Result<RowChunk> {
        let rows = &self
            .state
            .tables
            .get(&table)
            .ok_or(Error::UnknownTable { table })?
            .rows;
        let lower = after.map_or(Bound::Unbounded, Bound::Excluded);
        let mut chunk = RowChunk::default();
        for (id, (ts, row)) in rows.range((lower, Bound::Unbounded)) {
            if chunk.rows.len() == self.max_rows {
                chunk.resume_after = chunk.rows.last().map(|(id, _, _)| *id);
                break;
            }
            chunk.rows.push((*id, *ts, row.clone()));
        }
        Ok(chunk)
    }
}

impl CheckpointSource for DurableState {
    fn next_chunk(&mut self, table: TableId, after: Option<RowId>) -> Result<RowChunk> {
        StateSource::new(self).next_chunk(table, after)
    }
}

/// Whether a directory without a valid manifest still holds data the protocol could have
/// acknowledged: a WAL segment with a valid frame or with an invalid header that is not a torn
/// empty segment (conservative, as in `read_wal`), a P0 checkpoint above timestamp 0, or an
/// id-named file with an id above 1 (only a completed bootstrap followed by a checkpoint writes
/// either; the format 2 bootstrap writes `<1>.sys` only, Phase 13a spec).
pub fn holds_data(vfs: &dyn Vfs, names: &[String]) -> Result<bool> {
    if names.iter().any(|n| {
        parse_checkpoint_name(n).is_some_and(|ts| ts > Timestamp::ZERO)
            || parse_file_name(n).is_some_and(|(id, _)| id > FileId(1))
    }) {
        return Ok(true);
    }
    for (_, segment) in list_segments(vfs)? {
        if segment_holds_data(&vfs.open(&segment)?.read_all()?) {
            return Ok(true);
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------------------------
// The checkpointer (Phase 13a spec, "Checkpointer v2")
// ---------------------------------------------------------------------------------------------

/// Files no longer used in memory, deleted by [`Checkpointer::cleanup`] once the current
/// manifest does not reference them. Cloned into components that drop files later (13b runs).
/// A leaf lock (rank 10): every hold is O(1) or O(ids pushed), and nothing is locked under it.
#[derive(Clone, Debug, Default)]
pub struct RetireQueue(Arc<Mutex<Vec<FileId>>>);

impl RetireQueue {
    fn lock(&self) -> MutexGuard<'_, Vec<FileId>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues `id` for deletion. The owner calls this once memory no longer uses the file; the
    /// file is deleted only after a durable manifest no longer references it.
    pub fn retire(&self, id: FileId) {
        self.lock().push(id);
    }

    /// Queues every id of `ids`.
    pub fn retire_all(&self, ids: impl IntoIterator<Item = FileId>) {
        self.lock().extend(ids);
    }

    /// The queued ids, in queue order (tests and reports).
    pub fn queued(&self) -> Vec<FileId> {
        self.lock().clone()
    }

    fn take(&self) -> Vec<FileId> {
        std::mem::take(&mut *self.lock())
    }
}

/// What the checkpointer wrote and deleted (exit criteria 2 and 9 measure through it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckpointStats {
    /// Manifests installed, lease extensions included.
    pub installs: u64,
    /// Lease extensions among `installs`.
    pub lease_extensions: u64,
    /// Install attempts that failed after the manifest file was created.
    pub failed_installs: u64,
    /// Bytes of the installed manifests.
    pub manifest_bytes: u64,
    /// Bytes of system files first referenced by an install.
    pub system_bytes: u64,
    /// Bytes of full-state table files first referenced by an install.
    pub table_bytes: u64,
    /// Bytes of run files first referenced by an install (13b).
    pub run_bytes: u64,
    /// Bytes of segment files (persisted projections) first referenced by an install (Phase
    /// 14).
    pub segment_bytes: u64,
    /// Bytes of index files (persisted indexes) first referenced by an install (Phase 14).
    pub index_bytes: u64,
    /// The largest buffer a component writer reported ([`Checkpointer::note_buffered`]).
    pub max_buffered: usize,
    /// Files deleted by cleanup and the orphan scan.
    pub deleted: u64,
    /// Derived entries an engine install could not build from its decision (an engine bug:
    /// the release fallback installs `rebuild-required` instead; Phase 14, code review of
    /// item 5b, L2). Tests and the crash loop assert it stays 0.
    pub derived_mismatches: u64,
}

impl CheckpointStats {
    fn add_file(&mut self, kind: FileKind, len: u64) {
        match kind {
            FileKind::System => self.system_bytes += len,
            FileKind::Table => self.table_bytes += len,
            FileKind::Run => self.run_bytes += len,
            FileKind::Segment => self.segment_bytes += len,
            FileKind::Index => self.index_bytes += len,
        }
    }
}

/// The component file encoders the full-state wrappers ([`Checkpointer::write_from_with`]) use:
/// the system file codec and the streaming table writer (Phase 13a item 2), or synthetic
/// writers in tests. Each method creates the id-named file `id` in place, writes it completely
/// and syncs it (not the directory: the wrapper syncs it once), returning its reference.
pub trait FullStateFiles {
    /// Writes the system file `id` for `header`: the catalog history of `header`,
    /// `replay_from = header.visible_ts` and `header.next_txn_id`.
    fn write_system(&mut self, vfs: &dyn Vfs, id: FileId, header: &DurableMeta) -> Result<FileRef>;

    /// Writes the full-state file `id` of `table` with `written_at = header.visible_ts`, its
    /// rows read from `source` in chunks. A broken chunk contract fails with
    /// `CheckpointCorrupted` naming the file. Returns the reference and the largest buffer
    /// the writer held.
    fn write_table(
        &mut self,
        vfs: &dyn Vfs,
        id: FileId,
        header: &DurableMeta,
        table: TableId,
        source: &mut dyn CheckpointSource,
    ) -> Result<(FileRef, usize)>;
}

/// The real component encoders (Phase 13a item 2's codecs): the system file from the catalog
/// history of the header ([`CatalogHistory::from_meta`]: the transitional source until the
/// engine keeps the history incrementally, item 5a) and the streaming [`TableFileWriter`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ComponentFileWriters;

impl FullStateFiles for ComponentFileWriters {
    fn write_system(&mut self, vfs: &dyn Vfs, id: FileId, header: &DurableMeta) -> Result<FileRef> {
        let history = CatalogHistory::from_meta(header)
            .map_err(|e| corrupted(&file_name(id, FileKind::System), e))?;
        write_system_file(vfs, id, header.visible_ts, header.next_txn_id, &history)
    }

    fn write_table(
        &mut self,
        vfs: &dyn Vfs,
        id: FileId,
        header: &DurableMeta,
        table: TableId,
        source: &mut dyn CheckpointSource,
    ) -> Result<(FileRef, usize)> {
        let meta = header
            .tables
            .get(&table)
            .ok_or(Error::UnknownTable { table })?;
        let mut writer = TableFileWriter::new(
            vfs,
            id,
            TableFileHeader {
                table,
                created_at: meta.created_at,
                written_at: header.visible_ts,
                next_sequence: meta.next_sequence,
            },
        )?;
        writer.push_all(|after| source.next_chunk(table, after))?;
        let buffered = writer.max_buffered();
        Ok((writer.finish()?, buffered))
    }
}

/// The id lease state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lease {
    /// Ids come from `[allocated, current.next_file_id)`; the lease is extended by a manifest
    /// write before an id beyond it is handed out.
    Durable,
    /// The upgrade path (review 13a-3.3): ids are handed out in memory without a limit, above
    /// every id on disk; the first install (the re-persist) sets `next_file_id` above them.
    Unleased,
}

/// The checkpointer (format 2): ADR 0012's single writer of manifests and the only component
/// that deletes durable files (Phase 13a spec, "Checkpointer v2"). In the engine it sits
/// behind the manifest mutex (rank 6); nothing may hold a store or authority lock while
/// calling [`Checkpointer::allocate`] or [`Checkpointer::install`].
///
/// Invariants:
/// - every id it hands out is below the `next_file_id` of a durable manifest (the id lease,
///   ADR 0018 amendment 1), except on the upgrade path, where the first install leases them;
/// - a manifest becomes current only after its file and the directory were synced, and every
///   new file it references was allocated here and is listed (writers synced it and the
///   directory before the install);
/// - no file the current manifest references is deleted; no deletion happens while a failed
///   install's manifest may still be chosen by a restart, or after a failed deletion, until a
///   later install succeeds (review 13a-2.2, 13a-5); manifests numbered above the one chosen at
///   recovery (`kept_manifests`) are never deleted by this process (review 13a-7).
pub struct Checkpointer {
    vfs: Arc<dyn Vfs>,
    current: ManifestV2,
    /// Whether `current` is known to be durable: this process wrote and synced it (bootstrap
    /// or an install). False for the manifest recovery chose (it may be readable but not
    /// durable, P0 rule) and for the synthesized manifest of an upgrade, until the first
    /// install: [`Checkpointer::cleanup`] and [`Checkpointer::remove_orphans`] delete
    /// nothing before.
    durable: bool,
    /// The next id to hand out.
    allocated: u64,
    /// The first id this checkpointer handed out: new files of an install must lie in
    /// `[first_id, allocated)`, and the orphan scan never touches them.
    first_id: u64,
    /// The `next_file_id` of the manifest this checkpointer started from (the one recovery
    /// chose): the orphan scan never deletes a file at or above it, even after a lease
    /// extension raised `current.next_file_id` (such a file is reported and left by this
    /// process, code review of item 4).
    chosen_next_file_id: u64,
    lease: Lease,
    retired: RetireQueue,
    kept_manifests: BTreeSet<String>,
    /// Deletions are suspended until the next successful install.
    suspended: bool,
    /// Files of failed installs whose manifest may survive a restart: never deleted at
    /// runtime (orphans for the next recovery).
    stranded: BTreeSet<FileId>,
    probe: Option<PhaseProbe>,
    stats: CheckpointStats,
}

/// The highest id among the id-named files in `names`.
pub fn highest_file_id(names: &[String]) -> Option<FileId> {
    names
        .iter()
        .filter_map(|n| parse_file_name(n).map(|(id, _)| id))
        .max()
}

/// `name` is absent from the directory listing (a failed `remove` of such a name counts as
/// removed, review 13a-2.6). A failing listing counts as present.
fn absent(vfs: &dyn Vfs, name: &str) -> bool {
    vfs.list()
        .is_ok_and(|names| names.binary_search_by(|n| n.as_str().cmp(name)).is_err())
}

/// `remove`, with a name that is already gone counting as removed.
fn remove_tolerant(vfs: &dyn Vfs, name: &str) -> Result<()> {
    match vfs.remove(name) {
        Ok(()) => Ok(()),
        Err(_) if absent(vfs, name) => Ok(()),
        Err(e) => Err(e),
    }
}

impl Checkpointer {
    fn with(
        vfs: Arc<dyn Vfs>,
        current: ManifestV2,
        first_id: u64,
        lease: Lease,
        probe: Option<PhaseProbe>,
    ) -> Self {
        let first_id = first_id.max(1);
        Self {
            vfs,
            durable: false,
            chosen_next_file_id: current.next_file_id.0,
            current,
            allocated: first_id,
            first_id,
            lease,
            retired: RetireQueue::default(),
            kept_manifests: BTreeSet::new(),
            suspended: false,
            stranded: BTreeSet::new(),
            probe,
            stats: CheckpointStats::default(),
        }
    }

    /// The checkpointer of a recovered format 2 database whose chosen (durable) manifest is
    /// `current`, with the directory listing `names`. Allocations start at `max(next_file_id,
    /// highest id on disk + 1)`, so the first one extends the lease above every file on disk
    /// (ADR 0018 amendment 1). Nothing is deleted before the first install of this
    /// checkpointer: the chosen manifest may be readable but not durable (P0 rule).
    pub fn recovered(
        vfs: Arc<dyn Vfs>,
        current: ManifestV2,
        names: &[String],
        probe: Option<PhaseProbe>,
    ) -> Self {
        let first = Self::first_free(&current, names);
        Self::with(vfs, current, first, Lease::Durable, probe)
    }

    /// The checkpointer of a format 1 database being upgraded: `synthesized` is the manifest
    /// recovery built in memory (entries without files, never encoded). Ids are handed out
    /// without a lease above every id on disk and above `synthesized.next_file_id`; no manifest
    /// is written by [`Checkpointer::allocate`], and nothing is deleted, until the first
    /// [`Checkpointer::install`] (the re-persist) succeeds, which sets `next_file_id` above
    /// every id handed out (review 13a-2.1, 13a-3.3).
    pub fn upgrading(
        vfs: Arc<dyn Vfs>,
        synthesized: ManifestV2,
        names: &[String],
        probe: Option<PhaseProbe>,
    ) -> Self {
        let first = Self::first_free(&synthesized, names);
        Self::with(vfs, synthesized, first, Lease::Unleased, probe)
    }

    fn first_free(current: &ManifestV2, names: &[String]) -> u64 {
        let above_disk = highest_file_id(names).map_or(1, |id| id.0.saturating_add(1));
        current.next_file_id.0.max(above_disk)
    }

    /// Manifests that recovery found numbered above the one it chose (`kept_manifests`, fixed
    /// at plan time): this process never deletes them (review 13a-7).
    pub fn set_kept_manifests(&mut self, names: impl IntoIterator<Item = String>) {
        self.kept_manifests = names.into_iter().collect();
    }

    /// Replaces the phase probe.
    pub fn set_probe(&mut self, probe: Option<PhaseProbe>) {
        self.probe = probe;
    }

    /// Removes and returns the phase probe (recovery reports its cleanup as its own phase).
    pub fn take_probe(&mut self) -> Option<PhaseProbe> {
        self.probe.take()
    }

    /// The current manifest.
    pub fn current(&self) -> &ManifestV2 {
        &self.current
    }

    /// The id the next [`Checkpointer::allocate`] hands out.
    pub fn next_id(&self) -> FileId {
        FileId(self.allocated)
    }

    /// Whether the current manifest is known to be durable (this process wrote and synced it:
    /// bootstrap or an install).
    pub fn is_durable(&self) -> bool {
        self.durable
    }

    /// Whether deletions are suspended (a failed deletion, or a failed install whose manifest
    /// could not be removed) until the next successful install.
    pub fn deletions_suspended(&self) -> bool {
        self.suspended
    }

    /// The retire queue, for components that drop files later.
    pub fn retire_queue(&self) -> RetireQueue {
        self.retired.clone()
    }

    /// Bytes written per kind, installs, `max_buffered`, deletions.
    pub fn stats(&self) -> &CheckpointStats {
        &self.stats
    }

    /// Records a component writer's largest buffer in [`CheckpointStats::max_buffered`].
    pub fn note_buffered(&mut self, bytes: usize) {
        self.stats.max_buffered = self.stats.max_buffered.max(bytes);
    }

    /// Counts a derived entry the engine's install replaced by its fallback
    /// (`CheckpointStats::derived_mismatches`).
    pub fn note_derived_mismatch(&mut self) {
        self.stats.derived_mismatches += 1;
    }

    /// The next id of the lease; if the lease is used up, first extends it by
    /// [`FILE_ID_LEASE`] (one manifest write) and hands the id out only after that manifest is
    /// durable. On the upgrade path no manifest is written (see
    /// [`Checkpointer::upgrading`]).
    ///
    /// # Errors
    ///
    /// The lease extension's error; no id is handed out then.
    pub fn allocate(&mut self) -> Result<FileId> {
        if self.lease == Lease::Durable && self.allocated >= self.current.next_file_id.0 {
            self.extend_lease(FILE_ID_LEASE)?;
        }
        let id = FileId(self.allocated);
        self.allocated += 1;
        Ok(id)
    }

    /// Ids left in the durable lease before the next allocation extends it (tests).
    pub fn lease_remaining(&self) -> u64 {
        self.current.next_file_id.0.saturating_sub(self.allocated)
    }

    /// Installs a manifest equal to the current one with `next_file_id = max(next_file_id,
    /// next id) + ids` (a lease extension). Recovery calls it before replay with a lease sized
    /// for its spills (review 13a-2.4); [`Checkpointer::allocate`] calls it with
    /// [`FILE_ID_LEASE`].
    ///
    /// # Errors
    ///
    /// `Unsupported` on the upgrade path (an extension would durably write the synthesized
    /// entries without files, review 13a-2.1); the install's errors.
    pub fn extend_lease(&mut self, ids: u64) -> Result<()> {
        if self.lease == Lease::Unleased {
            return Err(Error::Unsupported {
                message: "lease extension before the upgrade's re-persist".to_owned(),
            });
        }
        let mut next = self.current.clone();
        next.next_file_id = FileId(
            self.current
                .next_file_id
                .0
                .max(self.allocated)
                .saturating_add(ids),
        );
        let names = self.vfs.list()?;
        self.write_manifest(next, &names)?;
        self.stats.lease_extensions += 1;
        Ok(())
    }

    /// Writes `next` as manifest `n + 1` (`n` from the directory listing, ADR 0012; the
    /// checkpointer sets `n` and `next_file_id`), syncs it and the directory, and makes it
    /// current. Files the old manifest referenced and `next` does not are **not** deleted: the
    /// caller retires them once memory no longer uses them.
    ///
    /// Checked before anything is written (release builds too, review 13a-2.6): the system
    /// entry and every full-state entry name a file; a file the current manifest references
    /// keeps its reference and its kind; every other file (derived segment and index files
    /// included, Phase 14) was allocated by this checkpointer and is listed; `checkpoint_ts`
    /// does not go back. "Allocated by this checkpointer", not "by this checkpoint attempt":
    /// LSM flushes allocate run ids between installs, and a run flushed while one checkpoint
    /// installs is named by the next. The engine checks derived files against the attempt's
    /// own files (Phase 14 item 5a; review of item 3, L1).
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` naming the manifest for a violated check or rule; I/O errors.
    /// After an error the current manifest is unchanged and nothing is poisoned. If a failed
    /// manifest could not be removed (it may still be chosen by a restart), the files it
    /// references are never deleted by this process and deletions are suspended until a later
    /// install succeeds (review 13a-2.2).
    pub fn install(&mut self, mut next: ManifestV2) -> Result<()> {
        let names = self.vfs.list()?;
        let name = manifest_name(self.next_manifest_number(&names));
        let fail = |reason: String| Err(corrupted(&name, reason));
        if next.checkpoint_ts < self.current.checkpoint_ts {
            return fail(format!(
                "checkpoint_ts {} below the current {}",
                next.checkpoint_ts, self.current.checkpoint_ts
            ));
        }
        if next.system.file.is_none() {
            return fail("system entry without a file".to_owned());
        }
        for (table, c) in &next.tables {
            if let TableComponent::FullState(FullStateEntry { file: None, .. }) = c {
                return fail(format!("table {table}: full-state entry without a file"));
            }
        }
        let old: HashMap<FileId, (FileKind, FileRef)> = self
            .current
            .files()
            .map(|(kind, f)| (f.id, (kind, f)))
            .collect();
        let mut new_files = Vec::new();
        for (kind, f) in next.files() {
            match old.get(&f.id) {
                Some(&(k, o)) if k == kind && o == f => {}
                Some(&(k, _)) if k != kind => {
                    return fail(format!(
                        "file {} referenced as {} but the current manifest's reference is {}",
                        f.id.0,
                        kind.ext(),
                        k.ext()
                    ));
                }
                Some(_) => {
                    return fail(format!(
                        "file {} differs from the current manifest's reference",
                        f.id.0
                    ));
                }
                None => {
                    if !(self.first_id..self.allocated).contains(&f.id.0) {
                        return fail(format!(
                            "file {} was not allocated by this checkpointer",
                            f.id.0
                        ));
                    }
                    let file = file_name(f.id, kind);
                    if names.binary_search(&file).is_err() {
                        return fail(format!("file {file} missing"));
                    }
                    new_files.push((kind, f.len));
                }
            }
        }
        next.next_file_id = match self.lease {
            Lease::Durable => self.current.next_file_id,
            Lease::Unleased => FileId(
                self.current
                    .next_file_id
                    .0
                    .max(self.allocated.saturating_add(FILE_ID_LEASE)),
            ),
        };
        self.write_manifest(next, &names)?;
        for (kind, len) in new_files {
            self.stats.add_file(kind, len);
        }
        self.lease = Lease::Durable;
        Ok(())
    }

    fn next_manifest_number(&self, names: &[String]) -> u64 {
        names
            .iter()
            .filter_map(|n| parse_manifest_name(n))
            .max()
            .unwrap_or(0)
            .max(self.current.n)
            + 1
    }

    /// The install order of ADR 0012: create `MANIFEST-<n>`, append, `sync`, `sync_dir`, then
    /// `current = next`. On an error after the create, the file is removed and the directory
    /// synced; if that does not succeed, the attempt's files are stranded and deletions are
    /// suspended.
    fn write_manifest(&mut self, mut next: ManifestV2, names: &[String]) -> Result<()> {
        mark(self.probe.as_ref(), Phase::ManifestWrite);
        next.n = self.next_manifest_number(names);
        let name = manifest_name(next.n);
        let bytes = next.encode().map_err(|rule| corrupted(&name, rule))?;
        let vfs = self.vfs.as_ref();
        let mut file = vfs.create(&name)?;
        let written = file
            .append(&bytes)
            .and_then(|()| file.sync())
            .and_then(|()| vfs.sync_dir());
        drop(file);
        if let Err(e) = written {
            self.stats.failed_installs += 1;
            // A restart must not choose a manifest whose bytes may not be durable.
            let removed = remove_tolerant(vfs, &name).and_then(|()| vfs.sync_dir());
            if removed.is_err() {
                let referenced: BTreeSet<FileId> =
                    self.current.files().map(|(_, f)| f.id).collect();
                self.stranded.extend(
                    next.files()
                        .map(|(_, f)| f.id)
                        .filter(|id| !referenced.contains(id)),
                );
                self.suspended = true;
            }
            return Err(e);
        }
        self.stats.installs += 1;
        self.stats.manifest_bytes += bytes.len() as u64;
        self.current = next;
        self.durable = true;
        self.suspended = false;
        Ok(())
    }

    /// Deletes, unless deletions are suspended or the current manifest is not durable yet:
    /// retired files the current manifest does not reference (re-checked here, under the
    /// manifest mutex; a retired id it references stays queued); manifests numbered below the
    /// current one except `kept_manifests`; P0 `checkpoint-*.ckpt` files; `.tmp` files; WAL
    /// segments whose successor starts at or below `min_replay_from + 1` (ADR 0018: every
    /// component's `replay_from` is at or past their last record; persisted derived entries
    /// hold the WAL, `rebuild-required` ones never do: Phase 14 invariant P2). A retired file
    /// leaves the queue only after its `remove` (or a "not found") and the following
    /// `sync_dir` succeeded. Errors are not returned: the failed file stays queued and
    /// deletions are suspended until the next successful install (review 13a-5).
    pub fn cleanup(&mut self) {
        if self.suspended || !self.durable {
            return;
        }
        mark(self.probe.as_ref(), Phase::CheckpointCleanup);
        if self.try_cleanup().is_err() {
            self.suspended = true;
        }
    }

    fn try_cleanup(&mut self) -> Result<()> {
        let vfs = self.vfs.as_ref();
        let names = vfs.list()?;
        let referenced: BTreeSet<FileId> = self.current.files().map(|(_, f)| f.id).collect();

        // 1. Retired files.
        let mut queued = self.retired.take();
        queued.sort_unstable();
        queued.dedup();
        let mut keep = Vec::new();
        let mut removed = Vec::new();
        let mut result = Ok(());
        for id in queued {
            if self.stranded.contains(&id) {
                continue;
            }
            if referenced.contains(&id) || result.is_err() {
                keep.push(id);
                continue;
            }
            let listed = FileKind::ALL
                .into_iter()
                .map(|kind| file_name(id, kind))
                .find(|n| names.binary_search(n).is_ok());
            match listed.map_or(Ok(()), |n| remove_tolerant(vfs, &n)) {
                Ok(()) => removed.push(id),
                Err(e) => {
                    keep.push(id);
                    result = Err(e);
                }
            }
        }
        if !removed.is_empty() {
            match result.as_ref().map(|_| vfs.sync_dir()) {
                Ok(Ok(())) => self.stats.deleted += removed.len() as u64,
                Ok(Err(e)) => {
                    keep.append(&mut removed);
                    result = Err(e);
                }
                // Removed but not followed by a successful `sync_dir`: still queued.
                Err(_) => keep.append(&mut removed),
            }
        }
        self.retired.retire_all(keep);
        result?;

        // 2. Older manifests, P0 checkpoints, temporary files, covered segments.
        let mut obsolete: Vec<&String> = names
            .iter()
            .filter(|n| {
                parse_manifest_name(n)
                    .is_some_and(|k| k < self.current.n && !self.kept_manifests.contains(*n))
                    || parse_checkpoint_name(n).is_some()
                    || n.ends_with(".tmp")
            })
            .collect();
        let replayed_after = self.current.min_replay_from().next();
        let segments = list_segments(vfs)?;
        obsolete.extend(
            segments
                .windows(2)
                .filter(|w| w[1].0 <= replayed_after)
                .map(|w| &w[0].1),
        );
        if obsolete.is_empty() {
            return Ok(());
        }
        for name in &obsolete {
            remove_tolerant(vfs, name)?;
        }
        vfs.sync_dir()?;
        self.stats.deleted += obsolete.len() as u64;
        Ok(())
    }

    /// The orphan scan of recovery (Phase 13a spec, recovery step 6.4): deletes id-named files
    /// with an id below the current manifest's `next_file_id` that it does not reference,
    /// except ids this checkpointer handed out (their owners retire them) and stranded files,
    /// and returns their names. Files with ids at or above `next_file_id` are left. The caller
    /// runs it only after this recovery installed a manifest and only if no manifest numbered
    /// above the chosen one exists (ADR 0018 amendment 2); nothing happens while deletions are
    /// suspended or before the first install of an upgrade.
    ///
    /// # Errors
    ///
    /// A failed `remove` or `sync_dir` (deletions are then suspended); listing errors.
    pub fn remove_orphans(&mut self) -> Result<Vec<String>> {
        if self.suspended || !self.durable {
            return Ok(Vec::new());
        }
        let orphans = self.orphans()?;
        let vfs = self.vfs.as_ref();
        if orphans.is_empty() {
            return Ok(orphans);
        }
        let removed = orphans
            .iter()
            .try_for_each(|n| remove_tolerant(vfs, n))
            .and_then(|()| vfs.sync_dir());
        if let Err(e) = removed {
            self.suspended = true;
            return Err(e);
        }
        self.stats.deleted += orphans.len() as u64;
        Ok(orphans)
    }

    /// The names [`Checkpointer::remove_orphans`] would delete now, without deleting anything
    /// (recovery reports them as `orphans_kept` when it may not delete).
    ///
    /// # Errors
    ///
    /// The listing's I/O error.
    pub fn orphans(&self) -> Result<Vec<String>> {
        let referenced: BTreeSet<FileId> = self.current.files().map(|(_, f)| f.id).collect();
        let below = self
            .current
            .next_file_id
            .0
            .min(self.first_id)
            .min(self.chosen_next_file_id);
        Ok(self
            .vfs
            .list()?
            .into_iter()
            .filter(|n| {
                parse_file_name(n).is_some_and(|(id, _)| {
                    id.0 < below && !referenced.contains(&id) && !self.stranded.contains(&id)
                })
            })
            .collect())
    }

    /// [`Checkpointer::write_from`] with `state` as both the header and the source.
    pub fn write(&mut self, state: &DurableState) -> Result<bool> {
        self.write_with(state, &mut ComponentFileWriters)
    }

    /// [`Checkpointer::write`] with the given component encoders (tests).
    pub fn write_with(
        &mut self,
        state: &DurableState,
        files: &mut dyn FullStateFiles,
    ) -> Result<bool> {
        self.write_from_with(&state.meta(), &mut StateSource::new(state), files)
    }

    /// The full-state wrapper with the real component encoders ([`ComponentFileWriters`]); see
    /// [`Checkpointer::write_from_with`].
    ///
    /// # Errors
    ///
    /// As [`Checkpointer::write_from_with`].
    pub fn write_from(
        &mut self,
        header: &DurableMeta,
        source: &mut dyn CheckpointSource,
    ) -> Result<bool> {
        self.write_from_with(header, source, &mut ComponentFileWriters)
    }

    /// The full-state wrapper (`MirroredDurable` and, until item 5a, the engine; Phase 13a
    /// spec): writes a system
    /// file and one full-state file for **every** table of `header` (no carry-forward), syncs
    /// the directory, and installs a manifest of full-state components at `header.visible_ts`
    /// with a `rebuild-required` derived entry per projection and index. Then retires the files
    /// the previous manifest referenced. Returns `false` without doing anything if every
    /// component of the current manifest (not an upgrade's synthesized one) is already at
    /// `header.visible_ts`. The caller runs
    /// [`Checkpointer::cleanup`] afterwards.
    ///
    /// # Errors
    ///
    /// The writers' and the install's errors; the files this attempt created are retired (the
    /// checkpointer keeps the ones a possibly surviving manifest references) and the previous
    /// manifest stays in force.
    pub fn write_from_with(
        &mut self,
        header: &DurableMeta,
        source: &mut dyn CheckpointSource,
        files: &mut dyn FullStateFiles,
    ) -> Result<bool> {
        let ts = header.visible_ts;
        // A no-op only if every component is at `ts` (a lagging table's records above its
        // `replay_from` are in the WAL alone, code review of item 4), unless it is an
        // upgrade's synthesized manifest (no files yet: the re-persist must write them).
        if self.lease == Lease::Durable
            && self.current.checkpoint_ts == ts
            && self.current.min_replay_from() == ts
        {
            return Ok(false);
        }
        mark(self.probe.as_ref(), Phase::CheckpointWrite);
        let previous = self.current.clone();
        let mut created = Vec::new();
        let installed = self
            .write_components(header, source, files, &mut created)
            .and_then(|next| self.install(next));
        if let Err(e) = installed {
            self.retired.retire_all(created);
            return Err(e);
        }
        self.retire_replaced(&previous);
        Ok(true)
    }

    fn write_components(
        &mut self,
        header: &DurableMeta,
        source: &mut dyn CheckpointSource,
        files: &mut dyn FullStateFiles,
        created: &mut Vec<FileId>,
    ) -> Result<ManifestV2> {
        let ts = header.visible_ts;
        let vfs = self.vfs.clone();
        let id = self.allocate()?;
        created.push(id);
        let system = files.write_system(vfs.as_ref(), id, header)?;
        let mut tables = BTreeMap::new();
        for (&table, meta) in &header.tables {
            let id = self.allocate()?;
            created.push(id);
            let (file, buffered) = files.write_table(vfs.as_ref(), id, header, table, source)?;
            self.note_buffered(buffered);
            let entry = FullStateEntry {
                table,
                replay_from: ts,
                next_sequence: meta.next_sequence,
                file: Some(file),
            };
            tables.insert(table, TableComponent::FullState(entry));
        }
        vfs.sync_dir()?;
        let derived = header
            .projections
            .keys()
            .map(|&id| RepKey::Projection(id))
            .chain(header.indexes.keys().map(|&id| RepKey::Index(id)))
            .map(|key| (key, DerivedState::RebuildRequired))
            .collect();
        Ok(ManifestV2 {
            n: 0,
            checkpoint_ts: ts,
            next_file_id: self.current.next_file_id,
            system: SystemEntry {
                replay_from: ts,
                file: Some(system),
            },
            tables,
            derived,
        })
    }

    /// After a successful install: retires the files `previous` referenced that the current
    /// manifest does not.
    pub fn retire_replaced(&self, previous: &ManifestV2) {
        let now: BTreeSet<FileId> = self.current.files().map(|(_, f)| f.id).collect();
        self.retired.retire_all(
            previous
                .files()
                .map(|(_, f)| f.id)
                .filter(|id| !now.contains(id)),
        );
    }
}

/// The body of the empty system file the bootstrap writes (Phase 13a spec, "System component
/// file"): `replay_from = 0`, `next_txn_id = 0`, no catalog records (footer `count = 0`).
fn empty_system_body() -> Vec<u8> {
    let mut w = Writer::new();
    w.u64(0);
    w.u64(0);
    w.into_bytes()
}

/// Bootstrap in format 2 (ADR 0018, Phase 13a spec): refuses a directory that holds a database
/// ([`holds_data`] or a valid manifest), removes leftovers of an interrupted bootstrap, and
/// durably writes `<1>.sys` (empty history, `replay_from = 0`, `next_txn_id = 0`) and
/// `MANIFEST-1` with `next_file_id = 1 + FILE_ID_LEASE`.
///
/// # Errors
///
/// `DatabaseExists`; `Unsupported` for a newer binary's manifest; I/O errors (the leftovers are
/// removed by the next attempt).
pub fn bootstrap(vfs: Arc<dyn Vfs>, probe: Option<PhaseProbe>) -> Result<Checkpointer> {
    mark(probe.as_ref(), Phase::Create);
    let names = vfs.list()?;
    if newest_valid_manifest(vfs.as_ref(), &names)?.is_some() {
        return Err(Error::DatabaseExists);
    }
    if holds_data(vfs.as_ref(), &names)? {
        return Err(Error::DatabaseExists);
    }
    for name in &names {
        vfs.remove(name)?;
    }
    if !names.is_empty() {
        vfs.sync_dir()?;
    }
    let id = FileId(1);
    let mut writer = SmallFileWriter::create(vfs.as_ref(), FileKind::System, id)?;
    writer.append(&empty_system_body())?;
    let system = writer.finish(0)?;
    vfs.sync_dir()?;
    let manifest = ManifestV2 {
        n: 1,
        checkpoint_ts: Timestamp::ZERO,
        next_file_id: FileId(1 + FILE_ID_LEASE),
        system: SystemEntry {
            replay_from: Timestamp::ZERO,
            file: Some(system),
        },
        tables: BTreeMap::new(),
        derived: BTreeMap::new(),
    };
    let name = manifest_name(1);
    let bytes = manifest.encode().map_err(|rule| corrupted(&name, rule))?;
    let mut file = vfs.create(&name)?;
    file.append(&bytes)?;
    file.sync()?;
    vfs.sync_dir()?;
    drop(file);
    let mut checkpointer = Checkpointer::with(vfs, manifest, 2, Lease::Durable, probe);
    checkpointer.durable = true;
    checkpointer.stats.system_bytes = system.len;
    checkpointer.stats.manifest_bytes = bytes.len() as u64;
    checkpointer.stats.installs = 1;
    Ok(checkpointer)
}

#[cfg(test)]
mod v2_tests;
