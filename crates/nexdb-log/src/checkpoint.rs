//! Checkpoint and manifest files, the checkpointer and bootstrap (ADR 0002, 0012).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use nexdb_core::{Error, Result, RowChunk, RowId, TableId, Timestamp};

use crate::codec::{
    Reader, Writer, put_index_def, put_projection_def, put_row, put_row_id, put_table_def,
};
use crate::files::{
    FILE_ID_LEASE, FileId, FileKind, FileRef, SmallFileWriter, corrupted, file_name,
    parse_file_name,
};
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

/// Why encoding from a source failed.
enum SourceError {
    /// The source returned an error.
    Read(Error),
    /// The source broke the chunk contract.
    Contract(String),
}

/// Encodes a checkpoint file (magic, then the state) for `header` + `source`, byte-identical
/// to [`DurableState::encode`] of the same state. A table's rows go into their own buffer
/// while they are counted, because the count precedes the rows.
fn encode_checkpoint(
    header: &DurableMeta,
    source: &mut dyn CheckpointSource,
) -> std::result::Result<Vec<u8>, SourceError> {
    let mut w = Writer::new();
    for b in CHECKPOINT_MAGIC {
        w.u8(b);
    }
    w.u64(header.visible_ts.get());
    w.u64(header.catalog_version.get());
    w.u64(header.next_txn_id.get());
    w.len(header.tables.len());
    for (&id, t) in &header.tables {
        put_table_def(&mut w, &t.def);
        w.u64(t.created_at.get());
        w.u64(t.next_sequence);
        let mut rows = Writer::new();
        let mut count = 0usize;
        let mut after: Option<RowId> = None;
        loop {
            let chunk = source.next_chunk(id, after).map_err(SourceError::Read)?;
            let mut last = after;
            for (row_id, ts, row) in &chunk.rows {
                if last.is_some_and(|l| l >= *row_id) {
                    return Err(SourceError::Contract(format!(
                        "table {id}: {row_id:?} does not follow {last:?}"
                    )));
                }
                if *ts <= t.created_at || *ts > header.visible_ts {
                    return Err(SourceError::Contract(format!(
                        "table {id}: {row_id:?} commit_ts {ts} outside the table's lifetime"
                    )));
                }
                put_row_id(&mut rows, *row_id);
                rows.u64(ts.get());
                put_row(&mut rows, row);
                count += 1;
                last = Some(*row_id);
            }
            match chunk.resume_after {
                None => break,
                // The next chunk starts after every row of this one and strictly after the
                // previous resume point, so the scan terminates.
                Some(next) if last.is_none_or(|l| l <= next) && after.is_none_or(|a| a < next) => {
                    after = Some(next);
                }
                Some(next) => {
                    return Err(SourceError::Contract(format!(
                        "table {id}: resume point {next:?} after {after:?} does not advance"
                    )));
                }
            }
        }
        w.len(count);
        w.raw(&rows.into_bytes());
    }
    w.len(header.projections.len());
    for (def, created_at) in header.projections.values() {
        put_projection_def(&mut w, def);
        w.u64(created_at.get());
    }
    w.len(header.indexes.len());
    for (def, created_at) in header.indexes.values() {
        put_index_def(&mut w, def);
        w.u64(created_at.get());
    }
    Ok(w.into_bytes())
}

/// Writes checkpoints and manifests; the only component that deletes durable files.
pub struct Checkpointer {
    vfs: Arc<dyn Vfs>,
    probe: Option<PhaseProbe>,
    /// The manifest this checkpointer's state is based on.
    current: Option<Manifest>,
}

impl Checkpointer {
    /// A checkpointer whose current manifest is `current` (`None` before bootstrap).
    pub fn new(vfs: Arc<dyn Vfs>, current: Option<Manifest>, probe: Option<PhaseProbe>) -> Self {
        Self {
            vfs,
            probe,
            current,
        }
    }

    /// Replaces the phase probe (recovery reports its own phases while it checkpoints).
    pub fn set_probe(&mut self, probe: Option<PhaseProbe>) {
        self.probe = probe;
    }

    /// The current manifest.
    pub fn manifest(&self) -> Option<&Manifest> {
        self.current.as_ref()
    }

    /// The timestamp of the current manifest's checkpoint.
    pub fn checkpoint_ts(&self) -> Option<Timestamp> {
        self.current.as_ref().map(|m| m.checkpoint_ts)
    }

    /// [`Checkpointer::write_from`] with `state` as both the header and the source.
    pub fn write(&mut self, state: &DurableState) -> Result<bool> {
        self.write_from(&state.meta(), &mut StateSource::new(state))
    }

    /// Steps 1–2 of ADR 0012 for the state `header` + `source`: writes the checkpoint at
    /// `header.visible_ts` and a manifest naming it. Returns `false` without doing anything if
    /// the current manifest already names a checkpoint at `header.visible_ts`. On success the
    /// caller runs [`Checkpointer::cleanup`].
    ///
    /// The file is byte-identical to [`DurableState::encode`] of the same state (format
    /// unchanged). Rows are read table by table in chunks; a source that breaks the chunk
    /// contract (rows not strictly ascending, a row `commit_ts` outside the table's lifetime,
    /// a resume point that does not advance) fails with `CheckpointCorrupted` before any file
    /// is written, so it never replaces a valid checkpoint.
    pub fn write_from(
        &mut self,
        header: &DurableMeta,
        source: &mut dyn CheckpointSource,
    ) -> Result<bool> {
        let ts = header.visible_ts;
        if self.checkpoint_ts() == Some(ts) {
            return Ok(false);
        }
        let vfs = self.vfs.as_ref();
        let names = vfs.list()?;

        mark(self.probe.as_ref(), Phase::CheckpointWrite);
        let name = checkpoint_name(ts);
        let bytes = encode_checkpoint(header, source).map_err(|e| match e {
            SourceError::Read(e) => e,
            SourceError::Contract(reason) => Error::CheckpointCorrupted {
                file: name.clone(),
                reason,
            },
        })?;
        let tmp = format!("{name}.tmp");
        if names.contains(&tmp) {
            vfs.remove(&tmp)?;
        }
        let mut file = vfs.create(&tmp)?;
        file.append(&bytes)?;
        file.sync()?;
        vfs.rename(&tmp, &name)?;
        vfs.sync_dir()?;

        mark(self.probe.as_ref(), Phase::ManifestWrite);
        let n = names
            .iter()
            .filter_map(|n| parse_manifest_name(n))
            .max()
            .unwrap_or(0)
            + 1;
        let manifest = Manifest {
            n,
            checkpoint: name,
            checkpoint_ts: ts,
            checkpoint_len: bytes.len() as u64,
            checkpoint_crc: crc32c::crc32c(&bytes),
        };
        let manifest_file = manifest_name(n);
        let mut file = vfs.create(&manifest_file)?;
        let durable = file
            .append(&manifest.encode())
            .and_then(|()| file.sync())
            .and_then(|()| vfs.sync_dir());
        if let Err(e) = durable {
            // A restart must not choose a manifest whose bytes may not be durable.
            let _ = vfs.remove(&manifest_file);
            let _ = vfs.sync_dir();
            return Err(e);
        }
        self.current = Some(manifest);
        Ok(true)
    }

    /// Step 3: deletes manifests and checkpoints older than the current manifest, temporary
    /// files, and WAL segments whose successor starts at or below `checkpoint_ts + 1`. Errors
    /// are ignored; cleanup repeats later.
    pub fn cleanup(&self) {
        let Some(current) = &self.current else { return };
        mark(self.probe.as_ref(), Phase::CheckpointCleanup);
        let _ = self.try_cleanup(current);
    }

    fn try_cleanup(&self, current: &Manifest) -> Result<()> {
        let vfs = self.vfs.as_ref();
        let names = vfs.list()?;
        let mut obsolete: Vec<&String> = names
            .iter()
            .filter(|n| {
                parse_manifest_name(n).is_some_and(|k| k < current.n)
                    || parse_checkpoint_name(n).is_some_and(|ts| ts < current.checkpoint_ts)
                    || n.ends_with(".tmp")
            })
            .collect();
        let segments = list_segments(vfs)?;
        let covered = segments
            .windows(2)
            .filter(|w| w[1].0 <= current.checkpoint_ts.next())
            .map(|w| &w[0].1);
        obsolete.extend(covered);
        for name in obsolete {
            vfs.remove(name)?;
        }
        vfs.sync_dir()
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

/// Bootstrap (ADR 0012): refuses a directory that holds a database, removes leftovers of an
/// interrupted bootstrap, and durably writes the empty checkpoint and `MANIFEST-1`.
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
    // The bootstrap checkpoint is reported as `Create`, not as a regular checkpoint.
    let mut checkpointer = Checkpointer::new(vfs, None, None);
    checkpointer.write(&DurableState::default())?;
    checkpointer.set_probe(probe);
    Ok(checkpointer)
}

// ---------------------------------------------------------------------------------------------
// Checkpointer v2 (Phase 13a spec, "Checkpointer v2")
// ---------------------------------------------------------------------------------------------

/// Files no longer used in memory, deleted by [`CheckpointerV2::cleanup`] once the current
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
    /// The largest buffer a component writer reported ([`CheckpointerV2::note_buffered`]).
    pub max_buffered: usize,
    /// Files deleted by cleanup and the orphan scan.
    pub deleted: u64,
}

impl CheckpointStats {
    fn add_file(&mut self, kind: FileKind, len: u64) {
        match kind {
            FileKind::System => self.system_bytes += len,
            FileKind::Table => self.table_bytes += len,
            FileKind::Run => self.run_bytes += len,
        }
    }
}

/// The component file encoders the full-state wrappers ([`CheckpointerV2::write_from`]) use:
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

/// The format 2 checkpointer: ADR 0012's single writer of manifests and the only component
/// that deletes durable files (Phase 13a spec, "Checkpointer v2"). In the engine it sits
/// behind the manifest mutex (rank 6); nothing may hold a store or authority lock while
/// calling [`CheckpointerV2::allocate`] or [`CheckpointerV2::install`].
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
pub struct CheckpointerV2 {
    vfs: Arc<dyn Vfs>,
    current: ManifestV2,
    /// Whether `current` is known to be durable: this process wrote and synced it (bootstrap
    /// or an install). False for the manifest recovery chose (it may be readable but not
    /// durable, P0 rule) and for the synthesized manifest of an upgrade, until the first
    /// install: [`CheckpointerV2::cleanup`] and [`CheckpointerV2::remove_orphans`] delete
    /// nothing before.
    durable: bool,
    /// The next id to hand out.
    allocated: u64,
    /// The first id this checkpointer handed out: new files of an install must lie in
    /// `[first_id, allocated)`, and the orphan scan never touches them.
    first_id: u64,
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

impl CheckpointerV2 {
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
    /// is written by [`CheckpointerV2::allocate`], and nothing is deleted, until the first
    /// [`CheckpointerV2::install`] (the re-persist) succeeds, which sets `next_file_id` above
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

    /// The current manifest.
    pub fn current(&self) -> &ManifestV2 {
        &self.current
    }

    /// The id the next [`CheckpointerV2::allocate`] hands out.
    pub fn next_id(&self) -> FileId {
        FileId(self.allocated)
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

    /// The next id of the lease; if the lease is used up, first extends it by
    /// [`FILE_ID_LEASE`] (one manifest write) and hands the id out only after that manifest is
    /// durable. On the upgrade path no manifest is written (see
    /// [`CheckpointerV2::upgrading`]).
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

    /// Installs a manifest equal to the current one with `next_file_id = max(next_file_id,
    /// next id) + ids` (a lease extension). Recovery calls it before replay with a lease sized
    /// for its spills (review 13a-2.4); [`CheckpointerV2::allocate`] calls it with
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
    /// keeps its reference; every other file was allocated by this checkpointer and is listed;
    /// `checkpoint_ts` does not go back.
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
        let old: HashMap<FileId, FileRef> = self.current.files().map(|(_, f)| (f.id, f)).collect();
        let mut new_files = Vec::new();
        for (kind, f) in next.files() {
            match old.get(&f.id) {
                Some(o) if *o == f => {}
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
    /// component's `replay_from` is at or past their last record; derived entries never hold
    /// the WAL). A retired file leaves the queue only after its `remove` (or a "not found")
    /// and the following `sync_dir` succeeded. Errors are not returned: the failed file stays
    /// queued and deletions are suspended until the next successful install (review 13a-5).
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
        let vfs = self.vfs.as_ref();
        let referenced: BTreeSet<FileId> = self.current.files().map(|(_, f)| f.id).collect();
        let below = self.current.next_file_id.0.min(self.first_id);
        let orphans: Vec<String> = vfs
            .list()?
            .into_iter()
            .filter(|n| {
                parse_file_name(n).is_some_and(|(id, _)| {
                    id.0 < below && !referenced.contains(&id) && !self.stranded.contains(&id)
                })
            })
            .collect();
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

    /// [`CheckpointerV2::write_from`] with `state` as both the header and the source.
    pub fn write(&mut self, state: &DurableState, files: &mut dyn FullStateFiles) -> Result<bool> {
        self.write_from(&state.meta(), &mut StateSource::new(state), files)
    }

    /// The test-facing full-state wrapper (`MirroredDurable`; Phase 13a spec): writes a system
    /// file and one full-state file for **every** table of `header` (no carry-forward), syncs
    /// the directory, and installs a manifest of full-state components at `header.visible_ts`
    /// with a `rebuild-required` derived entry per projection and index. Then retires the files
    /// the previous manifest referenced. Returns `false` without doing anything if the current
    /// manifest (not an upgrade's synthesized one) is already at `header.visible_ts`. The caller runs
    /// [`CheckpointerV2::cleanup`] afterwards.
    ///
    /// # Errors
    ///
    /// The writers' and the install's errors; the files this attempt created are retired (the
    /// checkpointer keeps the ones a possibly surviving manifest references) and the previous
    /// manifest stays in force.
    pub fn write_from(
        &mut self,
        header: &DurableMeta,
        source: &mut dyn CheckpointSource,
        files: &mut dyn FullStateFiles,
    ) -> Result<bool> {
        let ts = header.visible_ts;
        // A no-op at the current manifest's timestamp, unless it is an upgrade's synthesized
        // manifest (no files yet: the re-persist must write them).
        if self.lease == Lease::Durable && self.current.checkpoint_ts == ts {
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
pub fn bootstrap_v2(vfs: Arc<dyn Vfs>, probe: Option<PhaseProbe>) -> Result<CheckpointerV2> {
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
    let mut checkpointer = CheckpointerV2::with(vfs, manifest, 2, Lease::Durable, probe);
    checkpointer.durable = true;
    checkpointer.stats.system_bytes = system.len;
    checkpointer.stats.manifest_bytes = bytes.len() as u64;
    checkpointer.stats.installs = 1;
    Ok(checkpointer)
}

#[cfg(test)]
mod v2_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::SimVfs;
    use crate::wal::{WalWriter, segment_name};

    fn state_at(ts: u64) -> DurableState {
        DurableState {
            visible_ts: Timestamp::new(ts),
            ..DurableState::default()
        }
    }

    #[test]
    fn manifest_round_trip_and_name_check() {
        let m = Manifest {
            n: 3,
            checkpoint: checkpoint_name(Timestamp::new(9)),
            checkpoint_ts: Timestamp::new(9),
            checkpoint_len: 10,
            checkpoint_crc: 7,
        };
        let bytes = m.encode();
        assert_eq!(Manifest::decode(&manifest_name(3), &bytes), Some(m));
        assert_eq!(Manifest::decode(&manifest_name(4), &bytes), None);
        for cut in 0..bytes.len() {
            assert_eq!(Manifest::decode(&manifest_name(3), &bytes[..cut]), None);
        }
    }

    #[test]
    fn bootstrap_then_checkpoints_and_cleanup() {
        let vfs = SimVfs::new(1);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let mut c = bootstrap(shared.clone(), None).unwrap();
        assert_eq!(
            vfs.list().unwrap(),
            vec![manifest_name(1), checkpoint_name(Timestamp::ZERO)]
        );
        assert!(matches!(
            bootstrap(shared.clone(), None),
            Err(Error::DatabaseExists)
        ));
        // Segments 1 and 5; a checkpoint at 4 covers segment 1.
        WalWriter::create(shared.clone(), Timestamp::new(1), 1 << 20, None).unwrap();
        WalWriter::create(shared.clone(), Timestamp::new(5), 1 << 20, None).unwrap();
        assert!(
            !c.write(&state_at(0)).unwrap(),
            "no-op at the same timestamp"
        );
        assert!(c.write(&state_at(4)).unwrap());
        c.cleanup();
        assert_eq!(
            vfs.list().unwrap(),
            vec![
                manifest_name(2),
                checkpoint_name(Timestamp::new(4)),
                segment_name(Timestamp::new(5))
            ]
        );
        let Some(crate::manifest::AnyManifest::V1(m)) =
            newest_valid_manifest(&vfs, &vfs.list().unwrap()).unwrap()
        else {
            panic!("expected a format 1 manifest")
        };
        assert_eq!(load_checkpoint(&vfs, &m).unwrap(), state_at(4));
        assert!(names_durable(&vfs));
    }

    fn names_durable(vfs: &SimVfs) -> bool {
        vfs.list()
            .unwrap()
            .iter()
            .all(|n| vfs.durable_content(n).is_some())
    }

    #[test]
    fn manifest_numbering_skips_leftovers_and_stale_tmp_is_replaced() {
        let vfs = SimVfs::new(1);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let mut c = bootstrap(shared.clone(), None).unwrap();
        vfs.create(&manifest_name(2))
            .unwrap()
            .append(b"torn")
            .unwrap();
        vfs.create(&format!("{}.tmp", checkpoint_name(Timestamp::new(3))))
            .unwrap();
        c.write(&state_at(3)).unwrap();
        assert_eq!(c.manifest().unwrap().n, 3);
        c.cleanup();
        assert_eq!(
            vfs.list().unwrap(),
            vec![manifest_name(3), checkpoint_name(Timestamp::new(3))]
        );
    }

    #[test]
    fn failed_manifest_sync_removes_the_manifest() {
        let vfs = SimVfs::new(2);
        let mut c = bootstrap(Arc::new(vfs.clone()), None).unwrap();
        vfs.fail_syncs_matching("MANIFEST-");
        assert!(c.write(&state_at(3)).is_err());
        assert!(!vfs.list().unwrap().contains(&manifest_name(2)));
        assert_eq!(c.manifest().unwrap().n, 1, "current manifest unchanged");
    }

    #[test]
    fn corrupt_checkpoint_is_detected() {
        let vfs = SimVfs::new(1);
        let shared: Arc<dyn Vfs> = Arc::new(vfs.clone());
        let mut c = bootstrap(shared, None).unwrap();
        c.write(&state_at(2)).unwrap();
        let m = c.manifest().unwrap().clone();
        let mut data = vfs.durable_content(&m.checkpoint).unwrap();
        data[10] ^= 1;
        vfs.overwrite(&m.checkpoint, data);
        assert!(matches!(
            load_checkpoint(&vfs, &m),
            Err(Error::CheckpointCorrupted { .. })
        ));
    }

    #[test]
    fn checkpoint_state_must_match_manifest_timestamp() {
        let vfs = SimVfs::new(1);
        let mut c = bootstrap(Arc::new(vfs.clone()), None).unwrap();
        c.write(&state_at(2)).unwrap();
        let mut m = c.manifest().unwrap().clone();
        m.checkpoint_ts = Timestamp::new(3);
        assert!(
            matches!(load_checkpoint(&vfs, &m), Err(Error::CheckpointCorrupted { reason, .. }) if reason.contains("manifest says"))
        );
        m.checkpoint = checkpoint_name(Timestamp::new(9));
        assert!(
            matches!(load_checkpoint(&vfs, &m), Err(Error::CheckpointCorrupted { reason, .. }) if reason.contains("missing"))
        );
    }

    #[test]
    fn bootstrap_removes_leftovers() {
        let vfs = SimVfs::new(1);
        vfs.create(&checkpoint_name(Timestamp::ZERO)).unwrap();
        vfs.create(&segment_name(Timestamp::new(1)))
            .unwrap()
            .append(b"NXWAL")
            .unwrap();
        vfs.create(&manifest_name(1))
            .unwrap()
            .append(b"torn")
            .unwrap();
        bootstrap(Arc::new(vfs.clone()), None).unwrap();
        assert_eq!(
            vfs.list().unwrap(),
            vec![manifest_name(1), checkpoint_name(Timestamp::ZERO)]
        );
    }

    #[test]
    fn holds_data_uses_the_segment_salt() {
        use crate::record::{CatalogChange, CatalogRecord, Record};
        use crate::wal::{HEADER_LEN, SegmentHeader};
        use nexdb_core::{CatalogVersion, TableDef, TableId};

        let vfs = SimVfs::new(1);
        let mut w =
            WalWriter::create(Arc::new(vfs.clone()), Timestamp::new(1), 1 << 20, None).unwrap();
        w.append(&Record::Catalog(CatalogRecord {
            commit_ts: Timestamp::new(1),
            catalog_version: CatalogVersion::new(1),
            change: CatalogChange::CreateTable(TableDef {
                id: TableId::ZERO,
                name: "t".to_owned(),
                columns: vec![],
                primary_key: nexdb_core::ColumnId::ZERO,
            }),
        }))
        .unwrap();
        let name = segment_name(Timestamp::new(1));
        assert!(holds_data(&vfs, &vfs.list().unwrap()).unwrap());
        let data = vfs.durable_content(&name).unwrap();
        let header = SegmentHeader::parse(&data).unwrap();
        let mut resalted = SegmentHeader::new(header.first_commit_ts, !header.salt).encode();
        resalted.extend_from_slice(&data[HEADER_LEN..]);
        vfs.overwrite(&name, resalted);
        assert!(!holds_data(&vfs, &vfs.list().unwrap()).unwrap());
    }

    mod write_from {
        use super::*;
        use crate::codec::strategies::{row, table_def};
        use crate::state::TableState;
        use nexdb_core::{
            CatalogVersion, ColumnId, IndexDef, IndexId, PartitionId, Row, TxnId, Value,
        };
        use proptest::prelude::*;

        fn id(seq: u64) -> RowId {
            RowId::new(PartitionId::ZERO, seq)
        }

        /// A state with arbitrary definitions and rows (not necessarily valid: the encoding
        /// does not validate), whose row timestamps lie in each table's lifetime.
        fn state() -> impl Strategy<Value = DurableState> {
            let rows = prop::collection::btree_map(any::<u64>(), (1u64..5, row()), 0..12);
            (
                prop::collection::vec((table_def(), rows, any::<u64>()), 0..4),
                0u64..3,
                any::<u64>(),
                any::<bool>(),
            )
                .prop_map(|(tables, extra, txn, index)| {
                    let mut s = DurableState {
                        visible_ts: Timestamp::new(10 + extra),
                        catalog_version: CatalogVersion::new(tables.len() as u64),
                        next_txn_id: TxnId::new(txn),
                        ..DurableState::default()
                    };
                    for (i, (mut def, rows, next_sequence)) in tables.into_iter().enumerate() {
                        let created = i as u64 + 1;
                        def.id = TableId::new(i as u32);
                        let mut t = TableState::new(def, Timestamp::new(created));
                        t.next_sequence = next_sequence;
                        for (seq, (age, row)) in rows {
                            t.rows.insert(id(seq), (Timestamp::new(created + age), row));
                        }
                        s.tables.insert(t.def.id, t);
                    }
                    if index && !s.tables.is_empty() {
                        let def = IndexDef {
                            id: IndexId::ZERO,
                            name: "i".to_owned(),
                            table: TableId::ZERO,
                            column: ColumnId::ZERO,
                        };
                        s.indexes.insert(IndexId::ZERO, (def, Timestamp::new(9)));
                    }
                    s
                })
        }

        fn reference(s: &DurableState) -> Vec<u8> {
            let mut w = Writer::new();
            for b in CHECKPOINT_MAGIC {
                w.u8(b);
            }
            s.encode(&mut w);
            w.into_bytes()
        }

        fn encoded(header: &DurableMeta, source: &mut dyn CheckpointSource) -> Vec<u8> {
            match encode_checkpoint(header, source) {
                Ok(bytes) => bytes,
                Err(SourceError::Read(e)) => panic!("{e}"),
                Err(SourceError::Contract(reason)) => panic!("{reason}"),
            }
        }

        proptest! {
            /// The chunked encoding equals the P0 encoding of the same state, for every chunk
            /// size (Phase 10 exit criterion 6: the checkpoint file is byte-identical).
            #[test]
            fn chunked_encoding_equals_state_encoding(s in state(), chunk in 1usize..6) {
                let expected = reference(&s);
                let header = s.meta();
                prop_assert_eq!(
                    &encoded(&header, &mut StateSource::with_chunk_rows(&s, chunk)),
                    &expected
                );
                let mut whole = s.clone();
                prop_assert_eq!(&encoded(&header, &mut whole), &expected);
                // The state a validator starts from holds exactly these rows.
                let rebuilt = DurableState::from_source(
                    &header,
                    &mut StateSource::with_chunk_rows(&s, chunk),
                )
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
                prop_assert_eq!(&reference(&rebuilt), &expected);
            }
        }

        /// A source that returns scripted chunks.
        struct Scripted(Vec<Result<RowChunk>>);

        impl CheckpointSource for Scripted {
            fn next_chunk(&mut self, _: TableId, _: Option<RowId>) -> Result<RowChunk> {
                if self.0.is_empty() {
                    return Ok(RowChunk::default());
                }
                self.0.remove(0)
            }
        }

        fn one_table_header(visible: u64) -> DurableMeta {
            let s = DurableState {
                visible_ts: Timestamp::new(visible),
                catalog_version: CatalogVersion::new(1),
                ..DurableState::default()
            };
            let mut meta = s.meta();
            meta.tables.insert(
                TableId::ZERO,
                crate::meta::TableMeta {
                    def: nexdb_core::TableDef {
                        id: TableId::ZERO,
                        name: "t".to_owned(),
                        columns: vec![nexdb_core::ColumnDef {
                            name: "k".to_owned(),
                            data_type: nexdb_core::DataType::Int64,
                            nullable: false,
                        }],
                        primary_key: ColumnId::ZERO,
                    },
                    created_at: Timestamp::new(1),
                    next_sequence: 10,
                },
            );
            meta
        }

        fn chunk(rows: &[(u64, u64)], resume_after: Option<u64>) -> Result<RowChunk> {
            Ok(RowChunk {
                rows: rows
                    .iter()
                    .map(|&(seq, ts)| {
                        let key = Value::Int64(i64::try_from(seq).unwrap());
                        (id(seq), Timestamp::new(ts), Row::new(vec![key]))
                    })
                    .collect(),
                resume_after: resume_after.map(id),
            })
        }

        #[test]
        fn a_source_breaking_the_chunk_contract_writes_nothing() {
            let cases: Vec<(Vec<Result<RowChunk>>, &str)> = vec![
                (vec![chunk(&[(2, 3), (1, 3)], None)], "does not follow"),
                (
                    vec![chunk(&[(1, 3)], Some(1)), chunk(&[(1, 3)], None)],
                    "does not follow",
                ),
                (vec![chunk(&[(1, 1)], None)], "lifetime"),
                (vec![chunk(&[(1, 6)], None)], "lifetime"),
                (vec![chunk(&[(4, 3)], Some(2))], "does not advance"),
                (
                    vec![chunk(&[], Some(2)), chunk(&[], Some(2))],
                    "does not advance",
                ),
            ];
            for (script, expected) in cases {
                let vfs = SimVfs::new(1);
                let mut c = bootstrap(Arc::new(vfs.clone()), None).unwrap();
                let before = vfs.list().unwrap();
                let err = c
                    .write_from(&one_table_header(5), &mut Scripted(script))
                    .unwrap_err();
                assert!(
                    matches!(&err, Error::CheckpointCorrupted { reason, .. } if reason.contains(expected)),
                    "{err}, expected {expected:?}"
                );
                assert_eq!(vfs.list().unwrap(), before, "nothing written");
                assert_eq!(c.checkpoint_ts(), Some(Timestamp::ZERO));
            }
            // A source error is returned as is.
            let vfs = SimVfs::new(1);
            let mut c = bootstrap(Arc::new(vfs.clone()), None).unwrap();
            let failing = Err(Error::Poisoned);
            assert_eq!(
                c.write_from(&one_table_header(5), &mut Scripted(vec![failing])),
                Err(Error::Poisoned)
            );
        }

        #[test]
        fn chunks_with_gaps_and_empty_chunks_are_accepted() {
            let vfs = SimVfs::new(1);
            let mut c = bootstrap(Arc::new(vfs.clone()), None).unwrap();
            let script = vec![
                chunk(&[(1, 2)], Some(3)),
                chunk(&[], Some(5)),
                chunk(&[(7, 5)], None),
            ];
            assert!(
                c.write_from(&one_table_header(5), &mut Scripted(script))
                    .unwrap()
            );
            assert_eq!(c.checkpoint_ts(), Some(Timestamp::new(5)));
            let state = load_checkpoint(&vfs, c.manifest().unwrap()).unwrap();
            let rows: Vec<RowId> = state.tables[&TableId::ZERO].rows.keys().copied().collect();
            assert_eq!(rows, vec![id(1), id(7)]);
            assert!(
                !c.write_from(&one_table_header(5), &mut Scripted(vec![]))
                    .unwrap(),
                "no-op at the current checkpoint_ts"
            );
        }
    }
}
