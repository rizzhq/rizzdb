//! The checkpointer and bootstrap (ADR-0002, docs/internals/mvcc-and-transactions.md, docs/internals/storage-and-wal.md),
//! the checkpoint source trait, and [`holds_data`], which tells a directory without a valid
//! manifest that holds a database's data. The full-state writer path is test support
//! (`crate::testing`).

use rizzdb_core::FxMap;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError};

use rizzdb_core::{Error, Result, RowChunk, RowId, TableId, Timestamp};

use crate::codec::Writer;
use crate::files::{
    FILE_ID_LEASE, FileId, FileKind, FileRef, SmallFileWriter, corrupted, file_name,
    parse_file_name,
};
use crate::manifest::{
    DerivedState, EditOp, EditUndo, FullStateEntry, MAX_MANIFEST_LEN, ManifestEdit, ManifestV2,
    SystemEntry, TableComponent, edit_frame,
};
pub use crate::manifest::{
    manifest_name, newest_valid_manifest, parse_checkpoint_name, parse_manifest_name,
};
#[cfg(feature = "testing")]
use crate::probe::{Phase, PhaseProbe, mark};
use crate::sync::{Mutex, MutexGuard};
use crate::vfs::{Vfs, VfsFile};
use crate::wal::{SegmentList, file_holds_data, list_segments};

/// Rows for a checkpoint, read in bounded chunks from a pinned snapshot: the engine reads
/// them from a maintenance pin, recovery and tests from a
/// `DurableState`.
pub trait CheckpointSource {
    /// Rows of `table` at the header's `visible_ts` after `after`, in `RowId` order.
    fn next_chunk(&mut self, table: TableId, after: Option<RowId>) -> Result<RowChunk>;
}

/// Whether a directory without a valid manifest still holds data the protocol could have
/// acknowledged: a WAL segment with a valid frame or with an invalid header that is not a torn
/// empty segment (conservative, as in `read_wal`); an older (format byte 2 to 5) or newer
/// (above 6) segment, whatever follows its header, a header-only one too, and a P0 segment
/// (byte 1) with a non-zero byte after its 16-byte header (by the segment's class);
/// a P0 checkpoint above timestamp 0, or an id-named file with an id above 1 (only a completed
/// bootstrap followed by a checkpoint writes either; the format 2 bootstrap writes `<1>.sys`
/// only), a leftover `.seg` file among them (an older database's projection file, no longer
/// an id-named file). The lock file [`crate::LOCK_FILE`] is not data.
pub fn holds_data(vfs: &dyn Vfs, names: &[String]) -> Result<bool> {
    if names.iter().any(|n| {
        parse_checkpoint_name(n).is_some_and(|ts| ts > Timestamp::ZERO)
            || parse_file_name(n).is_some_and(|(id, _)| id > FileId(1))
            || leftover_seg_id(n).is_some_and(|id| id > 1)
    }) {
        return Ok(true);
    }
    for (_, segment) in list_segments(vfs)? {
        if file_holds_data(&*vfs.open_read(&segment)?)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The id of a `<id:020>.seg` name: a removed column projection's file (ADR-0035), which is no
/// longer an id-named file ([`parse_file_name`] does not recognize it), but still an older
/// database's data for [`holds_data`].
fn leftover_seg_id(name: &str) -> Option<u64> {
    let digits = name.strip_suffix(".seg")?;
    if digits.len() != 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

// ---------------------------------------------------------------------------------------------
// The checkpointer (ADR-0036)
// ---------------------------------------------------------------------------------------------

/// Files no longer used in memory, deleted by [`Checkpointer::cleanup`] once the current
/// manifest (and no [`FileHold`]) references them. Each is queued with its kind, so cleanup
/// names it without listing the directory (ADR-0036 decision 6). Cloned into
/// components that drop files later (LSM runs). A leaf lock (`rank::LEAF`, rank 17): every hold is
/// O(1) or O(ids pushed), and nothing is locked under it.
#[derive(Clone, Debug)]
pub struct RetireQueue(Arc<Mutex<Vec<(FileId, FileKind)>>>);

impl Default for RetireQueue {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }
}

impl RetireQueue {
    fn lock(&self) -> MutexGuard<'_, Vec<(FileId, FileKind)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues file `id` of `kind` for deletion. The owner calls this once memory no longer
    /// uses the file; the file is deleted only after a durable manifest no longer references
    /// it.
    pub fn retire(&self, id: FileId, kind: FileKind) {
        self.lock().push((id, kind));
    }

    /// Queues every file of `files`.
    pub fn retire_all(&self, files: impl IntoIterator<Item = (FileId, FileKind)>) {
        self.lock().extend(files);
    }

    /// The queued files, in queue order (tests and reports).
    pub fn queued(&self) -> Vec<(FileId, FileKind)> {
        self.lock().clone()
    }

    fn take(&self) -> Vec<(FileId, FileKind)> {
        std::mem::take(&mut *self.lock())
    }
}

/// What the checkpointer wrote and deleted (exit criteria 2 and 9 measure through it).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckpointStats {
    /// Manifest changes installed (edits appended or rolled, whole manifests, lease extensions
    /// included; the bootstrap's manifest counts as one).
    pub installs: u64,
    /// Lease extensions among `installs`.
    pub lease_extensions: u64,
    /// Install attempts that failed after the manifest file was created or appended to.
    pub failed_installs: u64,
    /// Bytes written to manifest files: snapshots and edit frames.
    pub manifest_bytes: u64,
    /// Bytes of the edit frames appended (the rest of `manifest_bytes` is snapshots).
    pub edit_bytes: u64,
    /// New manifest files written with a snapshot (rolls; the bootstrap's included).
    pub rolls: u64,
    /// Bytes of system files first referenced by an install.
    pub system_bytes: u64,
    /// Bytes of full-state table files first referenced by an install.
    pub table_bytes: u64,
    /// Bytes of run files first referenced by an install.
    pub run_bytes: u64,
    /// Bytes of index files (persisted indexes) first referenced by an install.
    pub index_bytes: u64,
    /// Bytes of out-of-row blob files first referenced by an install (`ADR-0089`).
    pub blob_bytes: u64,
    /// The largest buffer a component writer reported ([`Checkpointer::note_buffered`]).
    pub max_buffered: usize,
    /// Files deleted by cleanup and the orphan scan.
    pub deleted: u64,
    /// Derived entries an engine install could not build from its decision (an engine bug:
    /// the release fallback installs `rebuild-required` instead). Tests and the crash loop
    /// assert it stays 0.
    pub derived_mismatches: u64,
    /// Names of recovery's frozen `orphans_kept` set deleted at this process's first
    /// successful install (the runtime orphan scan).
    pub runtime_orphans_deleted: u64,
}

impl CheckpointStats {
    fn add_file(&mut self, kind: FileKind, len: u64) {
        match kind {
            FileKind::System => self.system_bytes += len,
            FileKind::Table => self.table_bytes += len,
            FileKind::Run => self.run_bytes += len,
            FileKind::Index | FileKind::IndexSegment => self.index_bytes += len,
            FileKind::Blob => self.blob_bytes += len,
        }
    }
}

/// What an install did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstallOutcome {
    /// The files the install stopped referencing, with their kinds: the caller retires them
    /// once memory no longer uses them (the checkpoint's replaced files at once; an LSM
    /// table's runs when their handles drop).
    pub unreferenced: Vec<(FileId, FileKind)>,
    /// Whether the install wrote a new manifest file (a roll) rather than appending an edit.
    pub rolled: bool,
}

/// The default of [`Checkpointer::set_roll_min`]: a file rolls once its edits reach
/// `max(1 MiB, snapshot bytes)` (ADR-0036 decision 3).
pub const MANIFEST_ROLL_MIN: u64 = 1 << 20;

/// The current manifest file while edits are appended to it.
struct OpenLog {
    /// Its number.
    n: u64,
    salt: u64,
    file: Box<dyn VfsFile>,
    /// The last frame's `seq` (0: the snapshot alone).
    seq: u64,
    /// The file's length.
    len: u64,
    /// The snapshot frame's length.
    snapshot: u64,
    /// Bytes of the edit frames after it.
    edits: u64,
}

/// One registered backup hold (`docs/internals/storage-and-wal.md`): the held manifest's generation and files, plus the
/// effective WAL retention floor (accounting for active chunked-commit spans and `WalHold`s).
#[derive(Clone, Debug)]
struct HeldFile {
    manifest_n: u64,
    files: rizzdb_core::FxSet<FileId>,
    wal_min_replay_from: Timestamp,
}

/// One registered WAL-only hold for an in-flight or unflushed chunked transaction (`ADR-0081`).
#[derive(Clone, Debug)]
struct HeldWal {
    min_replay_from: Timestamp,
    /// When `Some(ts)`, this hold is automatically released once `current.min_replay_from() >= ts`.
    release_at: Option<Timestamp>,
}

#[derive(Debug, Default)]
struct HoldsState {
    next_id: u64,
    file_holds: BTreeMap<u64, HeldFile>,
    wal_holds: BTreeMap<u64, HeldWal>,
}

/// The holds of one checkpointer, shared with each [`FileHold`] and [`WalHold`] (a leaf lock:
/// O(1) per registration and release, O(holds) per cleanup read; nothing is locked under it).
#[derive(Clone, Debug, Default)]
struct Holds(Arc<Mutex<HoldsState>>);

impl Holds {
    fn lock(&self) -> MutexGuard<'_, HoldsState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Cloneable handle to register WAL-only retention holds for in-flight and committed chunked
/// transactions (`ADR-0081`) without acquiring the manifest mutex.
#[derive(Clone, Debug)]
pub struct WalHoldPool {
    holds: Holds,
}

impl WalHoldPool {
    /// Pins WAL segments needed to replay from `min_replay_from` until the returned [`WalHold`]
    /// is dropped or converted via [`WalHold::retain_until_flushed`].
    pub fn hold_wal(&self, min_replay_from: Timestamp) -> WalHold {
        let mut holds = self.holds.lock();
        holds.next_id += 1;
        let id = holds.next_id;
        holds.wal_holds.insert(
            id,
            HeldWal {
                min_replay_from,
                release_at: None,
            },
        );
        drop(holds);
        WalHold {
            id: Some(id),
            holds: self.holds.clone(),
        }
    }
}

/// RAII guard pinning WAL segments for an in-flight chunked transaction (`ADR-0081`).
#[derive(Debug)]
pub struct WalHold {
    id: Option<u64>,
    holds: Holds,
}

impl WalHold {
    /// Converts this in-flight hold into a post-commit hold that stays active until the
    /// checkpointer's `min_replay_from` reaches or exceeds `commit_ts`.
    pub fn retain_until_flushed(mut self, commit_ts: Timestamp) {
        if let Some(id) = self.id.take() {
            let mut holds = self.holds.lock();
            if let Some(h) = holds.wal_holds.get_mut(&id) {
                h.release_at = Some(commit_ts);
            }
        }
    }
}

impl Drop for WalHold {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.holds.lock().wal_holds.remove(&id);
        }
    }
}

/// While alive, no file the held manifest references is deleted and no WAL segment its
/// `wal_min_replay_from` needs is deleted (`docs/internals/storage-and-wal.md`, `ADR-0081`). Taken by
/// [`Checkpointer::hold`] under the manifest mutex; dropping it releases the hold.
#[derive(Debug)]
pub struct FileHold {
    id: u64,
    manifest: ManifestV2,
    min_replay_from: Timestamp,
    wal_min_replay_from: Timestamp,
    holds: Holds,
}

impl FileHold {
    /// The held manifest.
    pub fn manifest(&self) -> &ManifestV2 {
        &self.manifest
    }

    /// The oldest replay point of the held manifest itself (`manifest.min_replay_from()`).
    pub fn min_replay_from(&self) -> Timestamp {
        self.min_replay_from
    }

    /// The effective WAL retention floor pinned by this hold (`<= min_replay_from`), accounting
    /// for active chunked-commit spans and active WAL holds (`docs/internals/storage-and-wal.md`, `ADR-0081`).
    pub fn wal_min_replay_from(&self) -> Timestamp {
        self.wal_min_replay_from
    }
}

impl Drop for FileHold {
    fn drop(&mut self) {
        self.holds.lock().file_holds.remove(&self.id);
    }
}

/// The checkpointer (format 8): docs/internals/mvcc-and-transactions.md's single writer of manifests and the only component
/// that deletes durable files (ADR-0036). In the
/// engine it sits behind the manifest mutex (`rank::MANIFEST`, rank 8); nothing may hold a store or
/// authority lock while calling [`Checkpointer::allocate`] or [`Checkpointer::install_edit`].
///
/// Invariants (README invariants 3 and 6):
/// - every id it hands out is below the `next_file_id` of a durable manifest (the id lease,
///   docs/internals/storage-and-wal.md);
/// - a change becomes current only after it is durable: an edit frame appended and synced
///   (`sync_data`) to the current file, or a new file holding the snapshot (a roll) synced with
///   the directory; every new file it references was allocated here and has the recorded
///   length (writers synced it and the directory before the install);
/// - no edit is appended after a failed append or roll, nor after open (the first install
///   rolls), so a restart never sees an acknowledged edit after a tear;
/// - no file the current manifest or a [`FileHold`] references is deleted; superseded
///   manifests are deleted (and the directory synced) before any retired file or WAL segment,
///   so no older manifest that can still be chosen references a deleted file; no deletion
///   happens while a failed install's manifest or frame may still be chosen by a restart, or
///   after a failed deletion, until a later install succeeds (review 13a-2.2, 13a-5; ADR-0036
///   decision 5); manifests numbered above the one chosen at recovery (`kept_manifests`) are
///   never deleted by this process;
/// - no install or cleanup lists the directory.
pub struct Checkpointer {
    vfs: Arc<dyn Vfs>,
    current: ManifestV2,
    /// Whether `current` is known to be durable: this process wrote and synced it (bootstrap
    /// or an install). False for the manifest recovery chose (it may be readable but not
    /// durable, P0 rule), until the first install: [`Checkpointer::cleanup`] and
    /// [`Checkpointer::remove_orphans`] delete nothing before.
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
    retired: RetireQueue,
    kept_manifests: BTreeSet<String>,
    /// Deletions are suspended until the next successful install.
    suspended: bool,
    /// Files of failed installs whose manifest or frame may survive a restart: never deleted
    /// at runtime (orphans for the next recovery).
    stranded: BTreeSet<FileId>,
    /// Names recovery kept as orphans because it wrote no manifest and saw no newer one
    /// (the runtime orphan scan, docs/internals/storage-and-wal.md), frozen there and deleted (each
    /// re-checked) at this process's first successful install. Never recomputed: a run this
    /// process retires is never in it.
    deferred: BTreeSet<String>,
    /// The file edits are appended to; `None` (closed) after open and after a failed
    /// append or roll: the next install rolls.
    log: Option<OpenLog>,
    /// The number of the next roll attempt: above every `MANIFEST-*` recovery listed
    /// and every attempt of this process, failed ones included (ADR-0036 decision 5).
    /// `None` if `u64::MAX` was already reached or observed on disk.
    next_number: Option<u64>,
    /// The manifest numbers this process knows of (recovery's listing, its own rolls
    /// and failed attempts): cleanup deletes those below the current one, never listing.
    known: BTreeSet<u64>,
    /// Every file the current manifest references, with its kind and reference (the
    /// "referenced once" and "same reference" rules in O(edit)).
    referenced: FxMap<FileId, (FileKind, FileRef)>,
    /// A file rolls once its edits reach `max(roll_min, snapshot bytes)`.
    roll_min: u64,
    /// Hard cap on the manifest file length and on the resulting snapshot length (`ADR-0036`).
    max_manifest_len: usize,
    /// The WAL writer's segments ([`Checkpointer::set_segments`]); cleanup deletes no
    /// segment without it.
    segments: Option<SegmentList>,
    /// The live [`FileHold`]s (docs/internals/storage-and-wal.md).
    holds: Holds,
    #[cfg(feature = "testing")]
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

/// `remove`, with a name that is already gone counting as removed. After a failed remove,
/// [`Vfs::exists`] answers instead of a listing; a
/// failing `exists` counts as present.
fn remove_tolerant(vfs: &dyn Vfs, name: &str) -> Result<()> {
    remove_counted(vfs, name).map(|_| ())
}

/// [`remove_tolerant`], telling whether the file was removed (`false`: it was not there).
fn remove_counted(vfs: &dyn Vfs, name: &str) -> Result<bool> {
    match vfs.remove(name) {
        Ok(()) => Ok(true),
        Err(_) if vfs.exists(name).is_ok_and(|exists| !exists) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The reference index of `m`.
fn index_of(m: &ManifestV2) -> FxMap<FileId, (FileKind, FileRef)> {
    m.files().map(|(kind, f)| (f.id, (kind, f))).collect()
}

impl Checkpointer {
    fn with(vfs: Arc<dyn Vfs>, current: ManifestV2, first_id: u64) -> Self {
        let first_id = first_id.max(1);
        Self {
            vfs,
            durable: false,
            chosen_next_file_id: current.next_file_id.0,
            referenced: index_of(&current),
            next_number: current.n.checked_add(1),
            known: BTreeSet::from([current.n]),
            current,
            allocated: first_id,
            first_id,
            retired: RetireQueue::default(),
            kept_manifests: BTreeSet::new(),
            suspended: false,
            stranded: BTreeSet::new(),
            deferred: BTreeSet::new(),
            log: None,
            roll_min: MANIFEST_ROLL_MIN,
            max_manifest_len: MAX_MANIFEST_LEN,
            segments: None,
            holds: Holds::default(),
            #[cfg(feature = "testing")]
            probe: None,
            stats: CheckpointStats::default(),
        }
    }

    /// The checkpointer of a recovered database whose chosen (durable) manifest is `current`,
    /// with the directory listing `names` (recovery's; the last listing this checkpointer
    /// sees). Allocations start at `max(next_file_id, highest id on disk + 1)`, so the first
    /// one extends the lease above every file on disk (docs/internals/storage-and-wal.md). The manifests of
    /// the listing are the known ones, and the first roll is numbered above all of them.
    /// Nothing is deleted before the first install of this checkpointer, which rolls: the
    /// chosen manifest may be readable but not durable (P0 rule), and its tail may be torn.
    pub fn recovered(vfs: Arc<dyn Vfs>, current: ManifestV2, names: &[String]) -> Self {
        let first = Self::first_free(&current, names);
        let mut c = Self::with(vfs, current, first);
        c.known
            .extend(names.iter().filter_map(|n| parse_manifest_name(n)));
        c.next_number = c
            .known
            .last()
            .copied()
            .map_or(Some(1), |n| n.checked_add(1))
            .and_then(|n| c.next_number.map(|cur| cur.max(n)));
        c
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

    /// The WAL writer's segment list ([`crate::wal::WalWriter::segment_list`]): cleanup deletes
    /// covered segments from it, never listing (ADR-0036 decision 6).
    pub fn set_segments(&mut self, segments: SegmentList) {
        self.segments = Some(segments);
    }

    /// A file rolls once its edits reach `max(roll_min, snapshot bytes)` (ADR-0036 decision 3;
    /// 1 MiB by default, `LsmConfig::manifest_roll_min`).
    pub fn set_roll_min(&mut self, bytes: u64) {
        self.roll_min = bytes;
    }

    /// **Test support:** lowers the manifest snapshot and file size cap (capped at
    /// [`MAX_MANIFEST_LEN`]) so tests can exercise the 64 MiB limit deterministically without
    /// allocating tens of megabytes of run metadata (`ADR-0036`).
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn set_max_manifest_len(&mut self, bytes: usize) {
        self.max_manifest_len = bytes.min(MAX_MANIFEST_LEN);
    }

    /// Recovery kept `names` as orphans because it wrote no manifest and saw no newer manifest
    /// (the runtime orphan scan): delete exactly these at
    /// this process's first successful install, each re-checked then; never recomputed. Names
    /// already deferred stay.
    pub fn defer_orphans(&mut self, names: BTreeSet<String>) {
        self.deferred.extend(names);
    }

    /// Review of A1–A2 (M2): when frozen names wait, installs an empty edit (which runs the
    /// runtime orphan scan) and cleans up, so a quiet reopen's orphans go at the first
    /// checkpoint even with nothing else to install. A no-op without frozen names.
    ///
    /// # Errors
    ///
    /// As [`Checkpointer::install_edit`].
    pub fn install_for_deferred(&mut self) -> Result<()> {
        if self.deferred.is_empty() {
            return Ok(());
        }
        self.install_edit(&ManifestEdit::default())?;
        self.cleanup();
        Ok(())
    }

    /// The frozen orphan names still waiting for a successful install (tests).
    #[cfg(feature = "testing")]
    pub fn deferred_orphans(&self) -> &BTreeSet<String> {
        &self.deferred
    }

    /// Replaces the phase probe.
    #[cfg(feature = "testing")]
    pub fn set_probe(&mut self, probe: Option<PhaseProbe>) {
        self.probe = probe;
    }

    /// Removes and returns the phase probe (recovery reports its cleanup as its own phase).
    #[cfg(feature = "testing")]
    pub fn take_probe(&mut self) -> Option<PhaseProbe> {
        self.probe.take()
    }

    /// The directory (the full-state writer path of `crate::testing`).
    #[cfg(feature = "testing")]
    pub(crate) fn vfs(&self) -> &Arc<dyn Vfs> {
        &self.vfs
    }

    /// The phase probe (the full-state writer path of `crate::testing`).
    #[cfg(feature = "testing")]
    pub(crate) fn probe(&self) -> Option<&PhaseProbe> {
        self.probe.as_ref()
    }

    /// The current manifest (`n` is the number of the file holding it).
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
    /// or frame may survive) until the next successful install.
    pub fn deletions_suspended(&self) -> bool {
        self.suspended
    }

    /// Whether the next install appends to the current file (it rolls otherwise: after open,
    /// after a failure; the volume rules are checked at the install).
    pub fn log_open(&self) -> bool {
        self.log.is_some()
    }

    /// Closes the log, so the next install rolls (test support: the roll paths of the engine's
    /// fault tests; a closed log is otherwise only the state after open or a failure).
    #[doc(hidden)]
    #[cfg(feature = "testing")]
    pub fn close_log(&mut self) {
        self.log = None;
    }

    /// The files of failed installs this process never deletes (tests).
    #[cfg(feature = "testing")]
    pub fn stranded(&self) -> &BTreeSet<FileId> {
        &self.stranded
    }

    /// The manifest numbers this process knows of (tests).
    #[cfg(feature = "testing")]
    pub fn known_manifests(&self) -> &BTreeSet<u64> {
        &self.known
    }

    /// The retire queue, for components that drop files later.
    pub fn retire_queue(&self) -> RetireQueue {
        self.retired.clone()
    }

    /// File IDs that legitimately exist on disk outside the current manifest while awaiting
    /// deferred cleanup (retired, stranded, or deferred orphans from recovery).
    pub fn transient_file_ids(&self) -> rizzdb_core::FxSet<FileId> {
        let mut ids: rizzdb_core::FxSet<FileId> = self
            .retired
            .queued()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        ids.extend(self.stranded.iter().copied());
        for name in &self.deferred {
            if let Some((id, _)) = crate::files::parse_file_name(name) {
                ids.insert(id);
            }
        }
        ids
    }

    /// Lowest `FileId` that could have been allocated during this engine lifetime (`docs/internals/storage-and-wal.md`):
    /// IDs in `[session_first_id, allocated_next_id)` may belong to concurrent in-flight writes,
    /// flushes, or compactions not yet installed in the manifest.
    pub fn session_first_id(&self) -> FileId {
        FileId(
            self.current
                .next_file_id
                .0
                .min(self.first_id)
                .min(self.chosen_next_file_id),
        )
    }

    /// Next `FileId` not yet allocated by this checkpointer (IDs in `[session_first_id,
    /// allocated_next_id)` may belong to in-flight uncommitted writes or flushes).
    pub fn allocated_next_id(&self) -> FileId {
        FileId(self.allocated)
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

    /// Holds the current manifest's files and the WAL it needs (`docs/internals/storage-and-wal.md`, `ADR-0081`), O(files),
    /// until the returned guard drops. Samples active chunked-commit segment spans and active
    /// [`WalHold`]s so online backups pin and export every WAL segment required to replay
    /// chunked commits above `min_replay_from`.
    pub fn hold(&mut self) -> FileHold {
        let min_replay_from = self.current.min_replay_from();
        let files = self.referenced.keys().copied().collect();
        // Sample `SegmentList` before locking `holds` (never nest leaf locks).
        let seg_replay = self
            .segments
            .as_ref()
            .and_then(|s| s.earliest_required_segment(min_replay_from.next()))
            .map(|seg_ts| Timestamp::new(seg_ts.get().saturating_sub(1)));
        let mut holds = self.holds.lock();
        holds
            .wal_holds
            .retain(|_, h| h.release_at.is_none_or(|ts| min_replay_from < ts));
        let mut wal_min_replay_from = min_replay_from;
        if let Some(s) = seg_replay {
            wal_min_replay_from = wal_min_replay_from.min(s);
        }
        if let Some(w) = holds.wal_holds.values().map(|h| h.min_replay_from).min() {
            wal_min_replay_from = wal_min_replay_from.min(w);
        }
        holds.next_id += 1;
        let id = holds.next_id;
        holds.file_holds.insert(
            id,
            HeldFile {
                manifest_n: self.current.n,
                files,
                wal_min_replay_from,
            },
        );
        drop(holds);
        FileHold {
            id,
            manifest: self.current.clone(),
            min_replay_from,
            wal_min_replay_from,
            holds: self.holds.clone(),
        }
    }

    /// Returns a cloneable [`WalHoldPool`] for pinning WAL segments of chunked transactions
    /// (`ADR-0081`) without taking the manifest mutex.
    pub fn wal_hold_pool(&self) -> WalHoldPool {
        WalHoldPool {
            holds: self.holds.clone(),
        }
    }

    /// Whether any [`FileHold`] (online backup, docs/internals/storage-and-wal.md) is currently active on this
    /// checkpointer. Callers holding the manifest mutex are strictly ordered with [`Self::hold`].
    /// WAL-only [`WalHold`]s for chunked commits are tracked separately so they never spuriously
    /// block direct `bulk_load`.
    pub fn has_active_holds(&self) -> bool {
        !self.holds.lock().file_holds.is_empty()
    }

    /// Whether any in-flight chunked transaction holds a WAL pin (`release_at.is_none()`).
    /// Direct `bulk_load` must not inject a WAL timestamp gap while an in-flight chunked
    /// transaction is streaming `KIND_TXN_CHUNK` records across WAL segments (`docs/internals/storage-and-wal.md`, `ADR-0081`),
    /// whereas post-commit `WalHold`s (`release_at.is_some()`) are safe once checkpointed.
    pub fn has_in_flight_wal_holds(&self) -> bool {
        self.holds
            .lock()
            .wal_holds
            .values()
            .any(|h| h.release_at.is_none())
    }

    /// The next id of the lease; if the lease is used up, first extends it by
    /// [`FILE_ID_LEASE`] (one manifest edit) and hands the id out only after that edit is
    /// durable.
    ///
    /// # Errors
    ///
    /// The lease extension's error; no id is handed out then.
    pub fn allocate(&mut self) -> Result<FileId> {
        if self.allocated >= u64::MAX - 1 {
            return Err(corrupted(
                &self.target_name(),
                "file id space exhausted at u64::MAX".to_owned(),
            ));
        }
        if self.allocated >= self.current.next_file_id.0 {
            self.extend_lease(FILE_ID_LEASE)?;
        }
        if self.allocated >= self.current.next_file_id.0 {
            return Err(corrupted(
                &self.target_name(),
                "file id lease did not advance past allocated id".to_owned(),
            ));
        }
        let id = FileId(self.allocated);
        self.allocated = self.allocated.checked_add(1).ok_or_else(|| {
            corrupted(
                &self.target_name(),
                "file id space exhausted at u64::MAX".to_owned(),
            )
        })?;
        Ok(id)
    }

    /// Ids left in the durable lease before the next allocation extends it (tests).
    #[cfg(feature = "testing")]
    pub fn lease_remaining(&self) -> u64 {
        self.current.next_file_id.0.saturating_sub(self.allocated)
    }

    /// Installs a `NextFileId` edit raising `next_file_id` to `max(next_file_id, next id) +
    /// ids` (a lease extension). Recovery calls it before replay with a lease sized for its
    /// spills (review 13a-2.4); [`Checkpointer::allocate`] calls it with [`FILE_ID_LEASE`].
    ///
    /// # Errors
    ///
    /// The install's errors.
    pub fn extend_lease(&mut self, ids: u64) -> Result<()> {
        let base = self.current.next_file_id.0.max(self.allocated);
        let max_valid_next = u64::MAX - 1;
        let next_raw = match base.checked_add(ids) {
            Some(v) if v <= max_valid_next => v,
            _ if base < max_valid_next => max_valid_next,
            _ => {
                return Err(corrupted(
                    &self.target_name(),
                    "file id space exhausted at u64::MAX".to_owned(),
                ));
            }
        };
        let next = FileId(next_raw);
        // A lease extension does not run the runtime orphan scan.
        self.install_edit_with(&ManifestEdit::new(vec![EditOp::NextFileId { next }]), false)?;
        self.stats.lease_extensions += 1;
        Ok(())
    }

    /// The name an install's error names: the file the edit would go to.
    fn target_name(&self) -> String {
        manifest_name(
            self.log
                .as_ref()
                .map_or(self.next_number.unwrap_or(u64::MAX), |l| l.n),
        )
    }

    /// Validates `edit` against the current manifest, makes it durable (an appended frame and
    /// `sync_data`, or a roll) and applies it. Returns the files
    /// the edit stopped referencing, which the caller retires once memory no longer uses them.
    /// No directory listing; O(edit) work and I/O, except a roll's snapshot.
    ///
    /// Checked before anything is written (release builds too): every op applies
    /// ([`ManifestEdit::apply_to`]'s rules, `checkpoint_ts` never going back among them); a
    /// file the current manifest references keeps its kind and reference and is not
    /// referenced twice; every new file was allocated by this checkpointer, lies below
    /// `next_file_id` and exists with the recorded length; a touched derived entry's
    /// `replay_from` is at most `checkpoint_ts`. "Allocated by this checkpointer", not "by this
    /// attempt": LSM flushes allocate run ids between installs.
    ///
    /// A roll happens when the log is closed (after open, after a failure), when the file's
    /// edits reach `max(roll_min, snapshot bytes)`, or when the frame would take the file above
    /// [`MAX_MANIFEST_LEN`] (ADR-0036 decision 3).
    ///
    /// # Errors
    ///
    /// `CheckpointCorrupted` naming the manifest for a violated check; I/O errors. After an
    /// error the current manifest is unchanged and the log is closed if anything was written.
    /// A failed append strands the edit's new files and suspends deletions until the next
    /// successful install (the frame may be durable); a failed roll does the same if its file
    /// could not be removed (ADR-0036 decision 5).
    pub fn install_edit(&mut self, edit: &ManifestEdit) -> Result<InstallOutcome> {
        self.install_edit_with(edit, true)
    }

    fn check_snapshot_cap(&self, name: &str, m: &ManifestV2) -> Result<()> {
        let snapshot_len = m.encoded_len();
        if snapshot_len > self.max_manifest_len {
            return Err(Error::Unsupported {
                message: format!(
                    "{name}: manifest snapshot of {snapshot_len} bytes exceeds the {} byte limit",
                    self.max_manifest_len
                ),
            });
        }
        Ok(())
    }

    /// [`Checkpointer::install_edit`]; `scan`: run the runtime orphan scan after it.
    fn install_edit_with(&mut self, edit: &ManifestEdit, scan: bool) -> Result<InstallOutcome> {
        let name = self.target_name();
        let undo = edit
            .apply_undoable(&mut self.current)
            .map_err(|reason| corrupted(&name, reason))?;
        let (unreferenced, new_files) = match self.check_applied(&undo).and_then(|delta| {
            self.check_snapshot_cap(&name, &self.current)
                .map(|()| delta)
        }) {
            Ok(delta) => delta,
            Err(e) => {
                undo.restore(&mut self.current);
                return Err(e);
            }
        };
        debug_assert_eq!(
            self.current.check(),
            Ok(()),
            "a validated edit keeps every rule"
        );
        let new_ids: Vec<FileId> = new_files.iter().map(|(_, f)| f.id).collect();
        let written = match self.append_frame(edit, &new_ids) {
            Some(appended) => appended.map(|()| false),
            None => self.roll(&new_ids).map(|()| true),
        };
        let rolled = match written {
            Ok(rolled) => rolled,
            Err(e) => {
                undo.restore(&mut self.current);
                return Err(e);
            }
        };
        for (id, _) in &unreferenced {
            self.referenced.remove(id);
        }
        for (kind, f) in undo.files_after(&self.current) {
            self.referenced.insert(f.id, (kind, f));
        }
        for (kind, f) in &new_files {
            self.stats.add_file(*kind, f.len);
        }
        self.installed(scan);
        Ok(InstallOutcome {
            unreferenced,
            rolled,
        })
    }

    /// The checks of [`Checkpointer::install_edit`] on the applied edit: the files it stopped
    /// referencing and its new files.
    fn check_applied(&self, undo: &EditUndo) -> Result<FilesDelta> {
        let name = self.target_name();
        let fail = |reason: String| Err(corrupted(&name, reason));
        let before: FxMap<FileId, (FileKind, FileRef)> = undo
            .files_before()
            .into_iter()
            .map(|(k, f)| (f.id, (k, f)))
            .collect();
        let mut seen = rizzdb_core::FxSet::new();
        let mut new_files = Vec::new();
        for (kind, f) in undo.files_after(&self.current) {
            if !seen.insert(f.id) {
                return fail(format!("file id {} referenced twice", f.id.0));
            }
            let known = before.get(&f.id).or_else(|| self.referenced.get(&f.id));
            match known {
                Some(&(k, o)) if k == kind && o == f => {
                    if !before.contains_key(&f.id) {
                        return fail(format!("file id {} referenced twice", f.id.0));
                    }
                }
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
                    self.check_new_file(&name, kind, f)?;
                    new_files.push((kind, f));
                }
            }
        }
        for key in undo.touched_derived() {
            if let Some(r) = self
                .current
                .derived
                .get(&key)
                .and_then(DerivedState::replay_from)
                && r > self.current.checkpoint_ts
            {
                return fail(format!(
                    "derived entry {key:?}: replay_from {r} above checkpoint_ts {}",
                    self.current.checkpoint_ts
                ));
            }
        }
        let unreferenced = before
            .into_iter()
            .filter(|(id, _)| !seen.contains(id))
            .map(|(id, (kind, _))| (id, kind))
            .collect();
        Ok((unreferenced, new_files))
    }

    /// A file the current manifest does not reference: allocated by this checkpointer, below
    /// `next_file_id`, present with the recorded length (`exists`, then `open_read`: O(1) I/O,
    /// no listing). A broken rule is `CheckpointCorrupted`
    /// naming `manifest`; I/O errors are returned as they are.
    fn check_new_file(&self, manifest: &str, kind: FileKind, f: FileRef) -> Result<()> {
        let fail = |reason: String| Err(corrupted(manifest, reason));
        if kind == FileKind::Blob {
            // Blob files may be allocated either by this checkpointer (normal commits / bulk load)
            // or by a prior process's WAL-committed transaction that crashed before a manifest
            // edit recorded them (ADR-0089). In both cases the id must lie in 1..self.allocated
            // and below `next_file_id`.
            if f.id.0 == 0 || f.id.0 >= self.allocated {
                return fail(format!(
                    "blob file {} outside valid allocated range 1..{}",
                    f.id.0, self.allocated
                ));
            }
        } else if !(self.first_id..self.allocated).contains(&f.id.0) {
            return fail(format!(
                "file {} was not allocated by this checkpointer",
                f.id.0
            ));
        }
        if f.id >= self.current.next_file_id {
            return fail(format!(
                "file id {} not below next_file_id {}",
                f.id.0, self.current.next_file_id.0
            ));
        }
        let file = file_name(f.id, kind);
        if !self.vfs.exists(&file)? {
            return fail(format!("file {file} missing"));
        }
        let len = self.vfs.open_read(&file)?.len()?;
        if len != f.len {
            return fail(format!(
                "file {file} has {len} bytes, the reference {}",
                f.len
            ));
        }
        Ok(())
    }

    /// Appends `edit` to the open log and syncs it: `None` if the install must roll instead
    /// (the log is closed, its edits reached `max(roll_min, snapshot)`, or the frame would take
    /// the file above [`MAX_MANIFEST_LEN`]). A failed append closes the log, strands `new` and
    /// suspends deletions.
    fn append_frame(&mut self, edit: &ManifestEdit, new: &[FileId]) -> Option<Result<()>> {
        let max_len = self.max_manifest_len as u64;
        let log = self.log.as_mut()?;
        if log.edits >= self.roll_min.max(log.snapshot) {
            return None;
        }
        let frame = edit_frame(log.salt, log.seq + 1, edit).ok()?;
        if log.len + frame.len() as u64 > max_len {
            return None;
        }
        #[cfg(feature = "testing")]
        mark(self.probe.as_ref(), Phase::ManifestWrite);
        let written = log.file.append(&frame).and_then(|()| log.file.sync_data());
        if let Err(e) = written {
            // The frame may be durable: nothing the edit removed is deleted (it stays current
            // here) and nothing it added is deleted (stranded), and no frame follows a tear.
            self.stats.failed_installs += 1;
            self.log = None;
            self.stranded.extend(new.iter().copied());
            self.suspended = true;
            return Some(Err(e));
        }
        log.seq += 1;
        log.len += frame.len() as u64;
        log.edits += frame.len() as u64;
        self.stats.edit_bytes += frame.len() as u64;
        self.stats.manifest_bytes += frame.len() as u64;
        Some(Ok(()))
    }

    /// A roll (ADR-0036 decision 3): `MANIFEST-<next_number>` (the counter counts every
    /// attempt) is created with the current manifest's snapshot under a new salt, synced, and
    /// the directory synced; it is then the open log. Any failure closes the log. If the failed
    /// file cannot be removed (it may be chosen by a restart), `new` is stranded and deletions
    /// are suspended, and its name stays known, so cleanup removes a surviving one after a
    /// later roll succeeds; once removed and the directory synced, it is forgotten.
    fn roll(&mut self, new: &[FileId]) -> Result<()> {
        let n = self.next_number.ok_or_else(|| {
            corrupted(
                &manifest_name(u64::MAX),
                "manifest number space exhausted at u64::MAX".to_owned(),
            )
        })?;
        let candidate_name = manifest_name(n);
        self.check_snapshot_cap(&candidate_name, &self.current)?;
        self.log = None;
        self.next_number = n.checked_add(1);
        let name = candidate_name;
        let vfs = self.vfs.clone();
        let previous_n = std::mem::replace(&mut self.current.n, n);
        let bytes = match self.current.encode(vfs.random_u64()) {
            Ok(bytes) => bytes,
            Err(rule) => {
                self.current.n = previous_n;
                return Err(corrupted(&name, rule));
            }
        };
        #[cfg(feature = "testing")]
        mark(self.probe.as_ref(), Phase::ManifestWrite);
        self.known.insert(n);
        let written = vfs.create(&name).and_then(|mut file| {
            file.append(&bytes)
                .and_then(|()| file.sync())
                .and_then(|()| vfs.sync_dir())
                .map(|()| file)
        });
        let file = match written {
            Ok(file) => file,
            Err(e) => {
                self.current.n = previous_n;
                self.stats.failed_installs += 1;
                // A restart must not choose a manifest whose bytes may not be durable.
                let removed = remove_tolerant(vfs.as_ref(), &name).and_then(|()| vfs.sync_dir());
                if removed.is_err() {
                    self.stranded.extend(new.iter().copied());
                    self.suspended = true;
                } else {
                    self.known.remove(&n);
                }
                return Err(e);
            }
        };
        let salt = u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes"));
        self.log = Some(OpenLog {
            n,
            salt,
            file,
            seq: 0,
            len: bytes.len() as u64,
            snapshot: bytes.len() as u64,
            edits: 0,
        });
        self.stats.rolls += 1;
        self.stats.manifest_bytes += bytes.len() as u64;
        Ok(())
    }

    /// After a successful install: durable, deletions resumed, the runtime orphan scan if
    /// `scan`.
    fn installed(&mut self, scan: bool) {
        self.stats.installs += 1;
        self.durable = true;
        self.suspended = false;
        if scan {
            // The install is durable, so the scan's errors are swallowed.
            self.remove_deferred();
        }
    }

    /// Installs a whole manifest as a roll (recovery's tests and the full-state writer path of
    /// `crate::testing`; the engine installs edits). The checkpointer sets `n` and
    /// `next_file_id`. Checked as [`Checkpointer::install_edit`] checks an edit, over the whole
    /// manifest (O(manifest)), and the system entry and every full-state entry must name a
    /// file.
    ///
    /// # Errors
    ///
    /// As [`Checkpointer::install_edit`].
    pub fn install(&mut self, mut next: ManifestV2) -> Result<InstallOutcome> {
        let name = manifest_name(self.next_number.ok_or_else(|| {
            corrupted(
                &manifest_name(u64::MAX),
                "manifest number space exhausted at u64::MAX".to_owned(),
            )
        })?);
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
        next.next_file_id = self.current.next_file_id;
        self.check_snapshot_cap(&name, &next)?;
        let mut new_files = Vec::new();
        for (kind, f) in next.files() {
            match self.referenced.get(&f.id) {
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
                    self.check_new_file(&name, kind, f)?;
                    new_files.push((kind, f));
                }
            }
        }
        let next_index = index_of(&next);
        let unreferenced = self
            .referenced
            .iter()
            .filter(|(id, _)| !next_index.contains_key(id))
            .map(|(id, (kind, _))| (*id, *kind))
            .collect();
        next.n = self.current.n;
        let previous = std::mem::replace(&mut self.current, next);
        let new_ids: Vec<FileId> = new_files.iter().map(|(_, f)| f.id).collect();
        if let Err(e) = self.roll(&new_ids) {
            self.current = previous;
            return Err(e);
        }
        self.referenced = next_index;
        for (kind, f) in new_files {
            self.stats.add_file(kind, f.len);
        }
        self.installed(true);
        Ok(InstallOutcome {
            unreferenced,
            rolled: true,
        })
    }

    /// The runtime orphan scan: after a
    /// successful install (which lifted any suspension), deletes each frozen name that is still
    /// id-named, unreferenced by the current manifest, not stranded and below
    /// `min(current.next_file_id, first_id, chosen_next_file_id)`; names that fail a check
    /// leave the set undeleted. Then `sync_dir`, the set cleared and the count added to
    /// [`CheckpointStats::runtime_orphans_deleted`]. The scan is attempted once (review of
    /// A1–A2, M1): a failed remove or `sync_dir` drops the remaining names, which the next
    /// recovery reports again, and does **not** suspend the general deletions: the frozen names
    /// belong to no manifest a restart could choose, so the cleanup's guarantees do not depend
    /// on them. Performs no directory listing.
    fn remove_deferred(&mut self) {
        if self.deferred.is_empty() || self.suspended || !self.durable {
            return;
        }
        #[cfg(feature = "testing")]
        mark(self.probe.as_ref(), Phase::RuntimeOrphanScan);
        let below = self
            .current
            .next_file_id
            .0
            .min(self.first_id)
            .min(self.chosen_next_file_id);
        let names = std::mem::take(&mut self.deferred);
        let doomed: Vec<String> = names
            .into_iter()
            .filter(|n| {
                parse_file_name(n).is_some_and(|(id, _)| {
                    // `stranded` ids were allocated by this checkpointer, so they are at or
                    // above `first_id` and the bound already excludes them; the check stays as
                    // defense in depth.
                    id.0 < below
                        && !self.referenced.contains_key(&id)
                        && !self.stranded.contains(&id)
                })
            })
            .collect();
        let vfs = self.vfs.clone();
        if doomed.is_empty() {
            return;
        }
        // Removes up to the first failure; the names from it on are dropped (the set is already
        // empty), left on disk for the next recovery's orphan scan.
        let removed = doomed
            .iter()
            .take_while(|n| remove_tolerant(vfs.as_ref(), n).is_ok())
            .count();
        // Removed but not followed by a successful `sync_dir`: possibly back after a crash,
        // and then the next recovery's orphans again; not counted.
        if removed > 0 && vfs.sync_dir().is_ok() {
            self.stats.deleted += removed as u64;
            self.stats.runtime_orphans_deleted += removed as u64;
        }
    }

    /// Deletes, unless deletions are suspended or the current manifest is not durable yet, in
    /// this order (ADR-0036 decision 6), without listing the directory:
    /// 1. the manifests this process knows of numbered below the current one, except
    ///    `kept_manifests`, then `sync_dir`; nothing below runs unless this succeeded;
    /// 2. retired files the current manifest and every [`FileHold`] do not reference
    ///    (re-checked here, under the manifest mutex; a referenced one stays queued), named by
    ///    their queued kind, then `sync_dir`;
    /// 3. WAL segments of [`Checkpointer::set_segments`]'s list whose successor starts at or
    ///    below `min_replay_from + 1` over the current manifest and every hold (docs/internals/storage-and-wal.md;
    ///    persisted derived entries hold the WAL, `rebuild-required` ones never do), then
    ///    `sync_dir`.
    ///
    /// A file or segment is removed only once no older manifest that references it remains. A
    /// retired file leaves the queue only after its `remove` (or a "not found") and the
    /// following `sync_dir` succeeded. Errors are not returned: the failed file stays queued
    /// and deletions are suspended until the next successful install (review 13a-5). P0
    /// checkpoints and `.tmp` files are removed by recovery only
    /// ([`Checkpointer::remove_leftovers`]).
    pub fn cleanup(&mut self) {
        if self.suspended || !self.durable {
            return;
        }
        #[cfg(feature = "testing")]
        mark(self.probe.as_ref(), Phase::CheckpointCleanup);
        if self.try_cleanup().is_err() {
            self.suspended = true;
        }
    }

    fn try_cleanup(&mut self) -> Result<()> {
        let vfs = self.vfs.clone();
        let vfs = vfs.as_ref();

        let current_min_replay = self.current.min_replay_from();
        let (held_manifests, held, held_replay) = {
            let mut holds = self.holds.lock();
            holds
                .wal_holds
                .retain(|_, h| h.release_at.is_none_or(|ts| current_min_replay < ts));
            let manifests: rizzdb_core::FxSet<u64> =
                holds.file_holds.values().map(|h| h.manifest_n).collect();
            let files: rizzdb_core::FxSet<FileId> = holds
                .file_holds
                .values()
                .flat_map(|h| h.files.iter().copied())
                .collect();
            let replay = holds
                .file_holds
                .values()
                .map(|h| h.wal_min_replay_from)
                .chain(holds.wal_holds.values().map(|h| h.min_replay_from))
                .min();
            (manifests, files, replay)
        };

        // 1. Superseded manifests, first (never unlink a manifest pinned by an active `FileHold`).
        let superseded: Vec<u64> = self
            .known
            .range(..self.current.n)
            .copied()
            .filter(|&n| {
                !self.kept_manifests.contains(&manifest_name(n)) && !held_manifests.contains(&n)
            })
            .collect();
        if !superseded.is_empty() {
            // Only actual removals count: a known name may already be gone.
            let mut removed = 0;
            for &n in &superseded {
                removed += u64::from(remove_counted(vfs, &manifest_name(n))?);
            }
            vfs.sync_dir()?;
            for n in &superseded {
                self.known.remove(n);
            }
            self.stats.deleted += removed;
        }

        // 2. Retired files.
        let mut queued = self.retired.take();
        queued.sort_unstable();
        queued.dedup();
        let mut keep = Vec::new();
        let mut removed = Vec::new();
        let mut result = Ok(());
        for (id, kind) in queued {
            if self.stranded.contains(&id) {
                continue;
            }
            if self.referenced.contains_key(&id) || held.contains(&id) || result.is_err() {
                keep.push((id, kind));
                continue;
            }
            match remove_tolerant(vfs, &file_name(id, kind)) {
                Ok(()) => removed.push((id, kind)),
                Err(e) => {
                    keep.push((id, kind));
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

        // 3. Covered WAL segments, from the writer's list.
        let Some(segments) = &self.segments else {
            return Ok(());
        };
        let replay = held_replay.map_or(self.current.min_replay_from(), |h| {
            h.min(self.current.min_replay_from())
        });
        let covered = segments.covered(replay.next());
        if covered.is_empty() {
            return Ok(());
        }
        for name in &covered {
            remove_tolerant(vfs, name)?;
        }
        vfs.sync_dir()?;
        segments.remove(&covered);
        self.stats.deleted += covered.len() as u64;
        Ok(())
    }

    /// Recovery's removal of P0 checkpoints and their temporary files
    /// (`checkpoint-<ts:020>.ckpt.tmp`) in its listing `names` (no runtime cleanup
    /// lists the directory, so only recovery finds them), then `sync_dir`. Any other `.tmp`
    /// name is not the engine's and stays. Nothing happens unless the
    /// current manifest is durable and deletions are not suspended.
    ///
    /// # Errors
    ///
    /// A failed `remove` or `sync_dir` (deletions are then suspended).
    pub fn remove_leftovers(&mut self, names: &[String]) -> Result<()> {
        if self.suspended || !self.durable {
            return Ok(());
        }
        let leftovers: Vec<&String> = names
            .iter()
            .filter(|n| {
                parse_checkpoint_name(n).is_some()
                    || is_p0_temporary(n)
                    || is_txn_spill_name(n)
                    || is_query_spill_name(n)
            })
            .collect();
        if leftovers.is_empty() {
            return Ok(());
        }
        let removed = leftovers
            .iter()
            .try_for_each(|n| remove_tolerant(self.vfs.as_ref(), n))
            .and_then(|()| self.vfs.sync_dir());
        if let Err(e) = removed {
            self.suspended = true;
            return Err(e);
        }
        self.stats.deleted += leftovers.len() as u64;
        Ok(())
    }

    /// Removes private spill temp files (`txn-spill-*.tmp`, `query-spill-*.tmp`) left behind by
    /// crashed processes. Safe even on a quiet reopen because spill files are never referenced by
    /// any manifest (ADR-0080, ADR-0081).
    ///
    /// # Errors
    ///
    /// A failed `remove` or `sync_dir` (deletions are then suspended).
    pub fn remove_spill_leftovers(&mut self, names: &[String]) -> Result<()> {
        if self.suspended {
            return Ok(());
        }
        let leftovers: Vec<&String> = names
            .iter()
            .filter(|n| is_txn_spill_name(n) || is_query_spill_name(n))
            .collect();
        if leftovers.is_empty() {
            return Ok(());
        }
        let removed = leftovers
            .iter()
            .try_for_each(|n| remove_tolerant(self.vfs.as_ref(), n))
            .and_then(|()| self.vfs.sync_dir());
        if let Err(e) = removed {
            self.suspended = true;
            return Err(e);
        }
        self.stats.deleted += leftovers.len() as u64;
        Ok(())
    }

    /// The orphan scan of recovery: deletes id-named files
    /// with an id below the current manifest's `next_file_id` that it does not reference,
    /// except ids this checkpointer handed out (their owners retire them) and stranded files,
    /// and returns their names. Files with ids at or above `next_file_id` are left. The caller
    /// runs it only after this recovery installed a manifest and only if no manifest numbered
    /// above the chosen one exists (docs/internals/storage-and-wal.md); nothing happens while deletions are
    /// suspended. Recovery's only: it lists the directory.
    ///
    /// # Errors
    ///
    /// A failed `remove` or `sync_dir` (deletions are then suspended); listing errors.
    pub fn remove_orphans(&mut self) -> Result<Vec<String>> {
        self.remove_orphans_filtered(true)
    }

    /// Pre-replay orphan scan: like [`Checkpointer::remove_orphans`], but skips `.blb` files
    /// because WAL replay may still reference unmanifested blob files committed before the crash
    /// (`ADR-0089`). Post-replay [`Checkpointer::remove_orphans`] sweeps any truly orphaned `.blb`
    /// files once WAL-referenced blobs are registered.
    ///
    /// # Errors
    ///
    /// As [`Checkpointer::remove_orphans`].
    pub fn remove_non_blob_orphans(&mut self) -> Result<Vec<String>> {
        self.remove_orphans_filtered(false)
    }

    fn remove_orphans_filtered(&mut self, include_blobs: bool) -> Result<Vec<String>> {
        if self.suspended || !self.durable {
            return Ok(Vec::new());
        }
        let orphans = self.orphans_filtered(include_blobs)?;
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
    /// (recovery reports them as `orphans_kept` when it may not delete). Lists the directory
    /// (recovery's only).
    ///
    /// # Errors
    ///
    /// The listing's I/O error.
    pub fn orphans(&self) -> Result<Vec<String>> {
        self.orphans_filtered(true)
    }

    fn orphans_filtered(&self, include_blobs: bool) -> Result<Vec<String>> {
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
                parse_file_name(n).is_some_and(|(id, kind)| {
                    (include_blobs || kind != FileKind::Blob)
                        && id.0 < below
                        && !self.referenced.contains_key(&id)
                        && !self.stranded.contains(&id)
                })
            })
            .collect())
    }
}

/// The files an applied edit stopped referencing and its new files.
type FilesDelta = (Vec<(FileId, FileKind)>, Vec<(FileKind, FileRef)>);

/// The body of the empty system file the bootstrap writes: `replay_from = 0`,
/// `next_txn_id = 0`, no catalog records (footer `count = 0`).
fn empty_system_body() -> Vec<u8> {
    let mut w = Writer::new();
    w.u64(0);
    w.u64(0);
    w.into_bytes()
}

/// Whether `name` is a file an interrupted `create` can leave, in a
/// directory [`holds_data`] found without data. The writers on the create path, none of which
/// uses a temporary name: the lock file [`crate::LOCK_FILE`] (`Vfs::lock`); `<1>.sys`
/// ([`SmallFileWriter::create`], in place; `<0>.sys` too); a manifest (`MANIFEST-1`, in
/// place, any number accepted); the WAL writer's first segment (`new_segment`, in place,
/// without data once `holds_data` said so) and a spare (`wal-spare-<n:020>.spare`, in place;
/// a rollover renames it to a segment name); and a P0 checkpoint at timestamp 0 (an older
/// binary's empty bootstrap checkpoint).
fn is_create_leftover(name: &str) -> bool {
    name == crate::LOCK_FILE
        || parse_file_name(name)
            .is_some_and(|(id, kind)| kind == FileKind::System && id <= FileId(1))
        || parse_manifest_name(name).is_some()
        || parse_checkpoint_name(name) == Some(Timestamp::ZERO)
        || crate::wal::parse_segment_name(name).is_some()
        || crate::wal::is_spare_name(name)
}

/// Whether `name` is the temporary name of a P0 checkpoint (`checkpoint-<ts:020>.ckpt.tmp`):
/// the only `.tmp` name an engine writes.
fn is_p0_temporary(name: &str) -> bool {
    name.strip_suffix(".tmp")
        .is_some_and(|base| parse_checkpoint_name(base).is_some())
}

/// Whether `name` is a private spilled write-set run (`txn-spill-<16hex>-<8hex>.tmp`, ADR-0081).
pub fn is_txn_spill_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix("txn-spill-")
        .and_then(|s| s.strip_suffix(".tmp"))
    else {
        return false;
    };
    let Some((txn_hex, seq_hex)) = rest.split_once('-') else {
        return false;
    };
    txn_hex.len() == 16
        && seq_hex.len() == 8
        && txn_hex.bytes().all(|b| b.is_ascii_hexdigit())
        && seq_hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `name` is a private query-operator spill file (`query-spill-<16hex>-<8hex>.tmp`,
/// ADR-0080).
pub fn is_query_spill_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix("query-spill-")
        .and_then(|s| s.strip_suffix(".tmp"))
    else {
        return false;
    };
    let Some((id_hex, seq_hex)) = rest.split_once('-') else {
        return false;
    };
    id_hex.len() == 16
        && seq_hex.len() == 8
        && id_hex.bytes().all(|b| b.is_ascii_hexdigit())
        && seq_hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Bootstrap in format 2 (docs/internals/storage-and-wal.md): refuses a directory that holds a database
/// (a valid manifest, a manifest of another format, a corrupted one, or [`holds_data`]) or a
/// file no interrupted `create` writes, removes leftovers of an interrupted
/// bootstrap (never [`crate::LOCK_FILE`]), and durably writes `<1>.sys` (empty
/// history, `replay_from = 0`, `next_txn_id = 0`) and `MANIFEST-1` with
/// `next_file_id = 1 + FILE_ID_LEASE`.
///
/// # Errors
///
/// `DatabaseExists` (an older manifest format among the reasons); `UnsupportedFormat` for a
/// newer manifest format and `Unsupported` for a newer binary's manifest; `DirectoryNotEmpty`
/// naming the first file that is not a leftover of an interrupted `create`, before anything is
/// removed; I/O errors (the leftovers are removed by the next attempt).
pub fn bootstrap(vfs: Arc<dyn Vfs>) -> Result<Checkpointer> {
    bootstrap_with(vfs, || Ok(())).map(|(c, ())| c)
}

/// [`bootstrap`], running `before_manifest` after cleaning leftovers and creating the initial
/// system file, strictly before `MANIFEST-1` is written so any crash before `MANIFEST-1` leaves
/// no manifest and any durable `MANIFEST-1` already has its initial WAL segment on disk.
pub(crate) fn bootstrap_with<T>(
    vfs: Arc<dyn Vfs>,
    before_manifest: impl FnOnce() -> Result<T>,
) -> Result<(Checkpointer, T)> {
    let names = vfs.list()?;
    // A valid manifest first (cheap); a manifest of an older format (on the magic
    // alone, format byte 0 only CRC-valid) counts as a database too. Only a manifest-less
    // directory reads the WAL segments (`holds_data`).
    match newest_valid_manifest(vfs.as_ref(), &names) {
        Ok(Some(_)) => return Err(Error::DatabaseExists),
        Ok(None) => {}
        Err(Error::UnsupportedFormat(u))
            if u.kind == rizzdb_core::FormatKind::Manifest && u.found < u.expected =>
        {
            return Err(Error::DatabaseExists);
        }
        // Per ADR-0036 decision 4, a CRC-valid snapshot whose file is corrupted is a
        // database too (`open` reports the corruption).
        Err(Error::CheckpointCorrupted(_)) => return Err(Error::DatabaseExists),
        Err(e) => return Err(e),
    }
    if holds_data(vfs.as_ref(), &names)? {
        return Err(Error::DatabaseExists);
    }
    // Only a name an interrupted `create` writes is a leftover; anything
    // else refuses the directory before a file is removed. So does an entry that is no
    // regular file (a sub-directory, a symbolic link): the engine makes none.
    if let Some(name) = names.iter().find(|n| !is_create_leftover(n)) {
        return Err(Error::DirectoryNotEmpty { name: name.clone() });
    }
    if let Some(name) = vfs.list_other()?.into_iter().next() {
        return Err(Error::DirectoryNotEmpty { name });
    }
    // The lock file is never deleted (docs/internals/storage-and-wal.md).
    let leftovers: Vec<&String> = names.iter().filter(|n| *n != crate::LOCK_FILE).collect();
    for name in &leftovers {
        vfs.remove(name)?;
    }
    if !leftovers.is_empty() {
        vfs.sync_dir()?;
    }
    let id = FileId(1);
    let mut writer = SmallFileWriter::create(vfs.as_ref(), FileKind::System, id)?;
    writer.append(&empty_system_body())?;
    let system = writer.finish(0)?;
    vfs.sync_dir()?;
    let init = before_manifest()?;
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
        index_segments: BTreeMap::new(),
        blobs: BTreeMap::new(),
    };
    let name = manifest_name(1);
    let bytes = manifest
        .encode(vfs.random_u64())
        .map_err(|rule| corrupted(&name, rule))?;
    let mut file = vfs.create(&name)?;
    file.append(&bytes)?;
    file.sync()?;
    vfs.sync_dir()?;
    let mut checkpointer = Checkpointer::with(vfs, manifest, 2);
    // This process wrote `MANIFEST-1` and synced it, so edits append to it (no
    // other process's tear can follow its snapshot).
    checkpointer.log = Some(OpenLog {
        n: 1,
        salt: u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes")),
        file,
        seq: 0,
        len: bytes.len() as u64,
        snapshot: bytes.len() as u64,
        edits: 0,
    });
    checkpointer.durable = true;
    checkpointer.stats.system_bytes = system.len;
    checkpointer.stats.manifest_bytes = bytes.len() as u64;
    checkpointer.stats.installs = 1;
    checkpointer.stats.rolls = 1;
    Ok((checkpointer, init))
}

#[cfg(test)]
mod edit_log_tests;
#[cfg(test)]
mod v2_tests;

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use crate::components::write_system_file;
    use crate::history::CatalogHistory;
    use crate::sim::SimVfs;
    use crate::sync::check_model;
    use rizzdb_core::TxnId;

    /// ADR-0036 & docs/internals/storage-and-wal.md: an active `FileHold` prevents `Checkpointer::cleanup` from deleting a
    /// superseded file while `FileHold` is alive, concurrent `RetireQueue::retire` calls racing
    /// `retired.take()` + `retired.retire_all(keep)` are never lost, and a final cleanup after
    /// `FileHold` drops deletes every retired file cleanly.
    #[test]
    fn loom_file_hold_and_retire_queue_preserve_held_and_concurrently_retired_files() {
        check_model(
            "checkpoint_file_hold_and_retire_queue_vs_cleanup",
            2,
            4,
            || {
                let sim = SimVfs::new(7);
                let vfs: Arc<dyn Vfs> = Arc::new(sim.clone());
                let mut ckpt = bootstrap(Arc::clone(&vfs)).unwrap();

                // System file `FileId(1)` is referenced by bootstrap's manifest (`M1`).
                let held_sys = ckpt.current().system.file.unwrap().id;
                let held_name = file_name(held_sys, FileKind::System);
                let hold = ckpt.hold();

                // Advance manifest to `sys2`, retiring `held_sys` while `hold` still protects it,
                // and pre-create an unreferenced run file `concurrent_run` that another thread will
                // retire concurrently with `cleanup()`.
                let sys2_id = ckpt.allocate().unwrap();
                let sys2 = write_system_file(
                    vfs.as_ref(),
                    sys2_id,
                    Timestamp::new(2),
                    TxnId::new(1),
                    &CatalogHistory::default(),
                )
                .unwrap();
                vfs.sync_dir().unwrap();
                let out = ckpt
                    .install_edit(&ManifestEdit::new(vec![EditOp::Checkpoint {
                        checkpoint_ts: Timestamp::new(2),
                        system: sys2,
                    }]))
                    .unwrap();
                let retire_q = ckpt.retire_queue();
                retire_q.retire_all(out.unreferenced);

                let concurrent_run = ckpt.allocate().unwrap();
                let run_name = file_name(concurrent_run, FileKind::Run);
                {
                    let mut rf = vfs.create(&run_name).unwrap();
                    rf.append(&[7u8; 16]).unwrap();
                    rf.sync().unwrap();
                    vfs.sync_dir().unwrap();
                }

                let sim_backup = sim.clone();
                let held_name_b = held_name.clone();
                let backup = loom::thread::spawn(move || {
                    let exists_while_held = sim_backup.exists(&held_name_b).unwrap();
                    drop(hold);
                    exists_while_held
                });

                let rq_worker = retire_q.clone();
                let dropper = loom::thread::spawn(move || {
                    rq_worker.retire(concurrent_run, FileKind::Run);
                });

                ckpt.cleanup();

                assert!(
                    backup.join().unwrap(),
                    "held file deleted while FileHold was still alive"
                );
                dropper.join().unwrap();

                // Final cleanup after both `FileHold` drop and concurrent `retire` have completed.
                ckpt.cleanup();
                assert!(
                    !sim.exists(&held_name).unwrap(),
                    "formerly-held file cleaned up"
                );
                assert!(
                    !sim.exists(&run_name).unwrap(),
                    "concurrently-retired run file was lost instead of cleaned up"
                );
                assert!(retire_q.queued().is_empty());
            },
        );
    }
}
