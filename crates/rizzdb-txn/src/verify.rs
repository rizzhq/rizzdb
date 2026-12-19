//! Online read-only consistency checker (`Engine::verify`) and rate-limited background checksum
//! scrubbing (`Engine::scrub_step` / `TaskName::Scrub`).
//!
//! `verify` inspects the database online without mutating state, holding a [`FileHold`] and a
//! blob-GC hold so concurrent checkpoints/compactions/GC cannot delete files while they are read:
//! 1. Re-reads and validates the active `MANIFEST-<n>` file on disk.
//! 2. Streams and checksum-verifies every manifest-referenced file (`.sys`, `.tbl`, `.idx`, `.run`
//!    row/column/index runs, `.seg` bitmap/JSON/FTS index segments, `.blb` out-of-row blobs) plus
//!    committed uncheckpointed `.blb` files in bounded memory (without polluting block caches).
//! 3. Verifies retained WAL segments after `manifest.min_replay_from()`.
//! 4. Detects orphan data/blob/index files on disk outside manifest/committed/transient sets.
//! 5. Streams every live table in bounded chunks to cross-check out-of-row `.blb` references,
//!    PK and secondary ordered indexes (forward presence + exact count + uniqueness), and ready
//!    bitmap, JSON bitmap, and full-text indexes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use rizzdb_core::{
    ColumnId, Error, IndexColumn as KeyIndexColumn, IndexDef, IndexId, IndexKind, Key, KeyRange,
    MAX_JSON_FLATTEN_DEPTH, Result, Row, RowId, TableId, Timestamp, Value, json_flatten_scalars,
};
use rizzdb_index::fts::tokenize;
use rizzdb_index::segment::bitmap::{BitmapSegmentExpect, BitmapSegmentReader, PositionHeader};
use rizzdb_index::segment::fulltext::{FtsSegmentExpect, FtsSegmentReader};
use rizzdb_index::segment::json_bitmap::{JsonBitmapSegmentReader, JsonSegmentExpect};
use rizzdb_log::blob::verify_blob_file_full;
use rizzdb_log::checkpoint::manifest_name;
use rizzdb_log::files::{FileId, FileKind, FileRef, file_name, open_small_file, parse_file_name};
use rizzdb_log::manifest::{IndexSegmentFamily, MAX_MANIFEST_LEN, ManifestV2, TableComponent};
use rizzdb_log::wal::{list_segments, verify_wal_segment_file, verify_wal_segments};
use rizzdb_lsm::colblock::BlockFormat;
use rizzdb_lsm::{RunHandle, Tree};

use crate::authority::lock_manifest;
use crate::clock::MonoTime;
use crate::events::Event;
use crate::stats::ScrubMetrics;
use crate::{EngineInner, FacetRequest, IndexColumn, JsonBitmapPred, Step, StorageTask, TaskName};

/// Options controlling [`EngineInner::verify`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifyOptions {
    /// Whether to run bounded cross-structure checks comparing live table rows against `.blb`
    /// references, PK/secondary ordered indexes, and ready bitmap/JSON/FTS indexes.
    pub check_cross_structures: bool,
    /// Whether to check for unreferenced orphan files on disk outside manifest/committed/transient
    /// file sets.
    pub check_orphans: bool,
}

impl Default for VerifyOptions {
    fn default() -> Self {
        Self {
            check_cross_structures: true,
            check_orphans: true,
        }
    }
}

/// Category of an integrity finding reported by [`EngineInner::verify`] or
/// [`EngineInner::scrub_step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VerifyFindingKind {
    /// Active manifest file on disk failed decode, CRC, or structural checks.
    ManifestCorrupted,
    /// A file referenced by the manifest or committed catalog is missing on disk.
    FileMissing,
    /// A `.sys`, `.tbl`, `.idx`, `.run`, or `.seg` file failed checksum or structural checks.
    FileCorrupted,
    /// A WAL segment failed header, framing, or CRC-32C verification.
    WalCorrupted,
    /// A live row references a `.blb` file that does not exist in the catalog or on disk.
    BlobMissing,
    /// A `.blb` file or referenced blob record failed chunk/payload/footer CRC or bounds checks.
    BlobCorrupted,
    /// An unreferenced data/index/blob file was found on disk outside known live/transient sets.
    OrphanFile,
    /// A secondary or primary-key index disagreed with the live table rows.
    IndexMismatch,
    /// An underlying VFS I/O error prevented completing a check.
    IoError,
}

impl std::fmt::Display for VerifyFindingKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ManifestCorrupted => f.write_str("manifest_corrupted"),
            Self::FileMissing => f.write_str("file_missing"),
            Self::FileCorrupted => f.write_str("file_corrupted"),
            Self::WalCorrupted => f.write_str("wal_corrupted"),
            Self::BlobMissing => f.write_str("blob_missing"),
            Self::BlobCorrupted => f.write_str("blob_corrupted"),
            Self::OrphanFile => f.write_str("orphan_file"),
            Self::IndexMismatch => f.write_str("index_mismatch"),
            Self::IoError => f.write_str("io_error"),
        }
    }
}

/// One integrity finding discovered by [`EngineInner::verify`] or [`EngineInner::scrub_step`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyFinding {
    /// Failure category.
    pub kind: VerifyFindingKind,
    /// Affected file, table, or index identifier.
    pub target: String,
    /// Diagnostic detail.
    pub detail: String,
}

impl std::fmt::Display for VerifyFinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {}: {}", self.kind, self.target, self.detail)
    }
}

/// Summary report returned by [`EngineInner::verify`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Manifest number verified.
    pub manifest_n: u64,
    /// Total non-WAL data/index/blob/system files verified.
    pub files_checked: u64,
    /// Total WAL segments verified.
    pub wal_segments_checked: u64,
    /// Live tables cross-checked.
    pub tables_checked: u64,
    /// Live indexes cross-checked.
    pub indexes_checked: u64,
    /// `.blb` files verified (full streaming chunk CRCs).
    pub blobs_checked: u64,
    /// Total on-disk bytes verified across files and WAL segments.
    pub bytes_checked: u64,
    /// All integrity findings discovered (`empty` means clean).
    pub findings: Vec<VerifyFinding>,
}

impl VerifyReport {
    /// Returns `true` iff zero integrity findings were discovered.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.findings.is_empty()
    }
}

/// Outcome of one incremental, rate-limited [`EngineInner::scrub_step`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScrubReport {
    /// Number of files verified in this step.
    pub files_scrubbed: u64,
    /// Total bytes verified in this step.
    pub bytes_scrubbed: u64,
    /// Corruption findings discovered in this step.
    pub findings: Vec<VerifyFinding>,
}

impl ScrubReport {
    /// Returns `true` iff zero findings were discovered in this step.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.findings.is_empty()
    }
}

/// One target item in the incremental background scrub queue.
#[derive(Clone, Debug)]
enum ScrubTarget {
    Small(FileKind, FileRef),
    Run {
        table: TableId,
        tree: Tree,
        run: rizzdb_log::manifest::RunRef,
        is_row_tree: bool,
    },
    IndexSeg {
        index: IndexId,
        family: IndexSegmentFamily,
        seg: rizzdb_log::manifest::IndexSegmentRef,
    },
    Blob(FileRef),
    WalSegment(String),
}

impl ScrubTarget {
    fn display_name(&self) -> String {
        match self {
            Self::Small(kind, fref) => file_name(fref.id, *kind),
            Self::Run { run, .. } => file_name(run.file.id, FileKind::Run),
            Self::IndexSeg { seg, .. } => file_name(seg.file.id, FileKind::IndexSegment),
            Self::Blob(fref) => file_name(fref.id, FileKind::Blob),
            Self::WalSegment(name) => name.clone(),
        }
    }
}

#[derive(Default)]
struct ScrubCursor {
    scrubbed_in_cycle: HashSet<String>,
    last_end: Option<MonoTime>,
    next_due: Option<MonoTime>,
}

/// Leaf-locked incremental background scrub state and atomic metrics on [`EngineInner`].
pub(crate) struct ScrubState {
    cursor: rizzdb_sync::sync::Mutex<ScrubCursor>,
    steps: AtomicU64,
    files_scrubbed: AtomicU64,
    bytes_scrubbed: AtomicU64,
    corruption_count: AtomicU64,
    last_step_ok: AtomicBool,
}

impl Default for ScrubState {
    fn default() -> Self {
        Self {
            cursor: rizzdb_sync::sync::Mutex::new(ScrubCursor::default()),
            steps: AtomicU64::new(0),
            files_scrubbed: AtomicU64::new(0),
            bytes_scrubbed: AtomicU64::new(0),
            corruption_count: AtomicU64::new(0),
            last_step_ok: AtomicBool::new(true),
        }
    }
}

impl ScrubState {
    pub(crate) fn metrics(&self) -> ScrubMetrics {
        ScrubMetrics {
            steps: self.steps.load(Ordering::Relaxed),
            files_scrubbed: self.files_scrubbed.load(Ordering::Relaxed),
            bytes_scrubbed: self.bytes_scrubbed.load(Ordering::Relaxed),
            corruption_count: self.corruption_count.load(Ordering::Relaxed),
            last_step_ok: self.last_step_ok.load(Ordering::Relaxed),
        }
    }
}

impl EngineInner {
    /// Returns a snapshot of background scrubbing metrics.
    pub(crate) fn scrub_metrics(&self) -> ScrubMetrics {
        self.tasks.scrub.metrics()
    }

    /// Runs a read-only online consistency check across the manifest, every referenced data/index/
    /// blob file, retained WAL segments, orphan files, and cross-structure table-vs-index and
    /// row-vs-blob invariants in bounded memory.
    ///
    /// Never mutates database files or in-memory state. Does not poison the engine on corruption
    /// findings; instead every finding is collected in [`VerifyReport::findings`].
    ///
    /// # Errors
    ///
    /// `Closed` after close, or `Poisoned` if the engine is already poisoned.
    pub fn verify(&self, options: VerifyOptions) -> Result<VerifyReport> {
        let _gate = self.close.enter()?;
        if self.poisoned() {
            return Err(Error::Poisoned);
        }

        let _blob_gc_hold = self.blobs.acquire_gc_hold();
        let (hold, transient_ids) = {
            let (mut cp, _rank) = lock_manifest(&self.checkpoint.manifest);
            let transient = cp.transient_file_ids();
            let hold = cp.hold();
            (hold, transient)
        };
        let held = hold.manifest();
        let mut report = VerifyReport {
            manifest_n: held.n,
            ..VerifyReport::default()
        };

        // 1. Re-read and verify the active MANIFEST-<n> on disk.
        self.verify_manifest_on_disk(held, &mut report);

        // Build catalog lookup for table/index formats (row vs column, bitmap/JSON/FTS metadata).
        let cat_snap = self.catalog_snapshot();
        let latest_ver = cat_snap.catalog.latest_catalog_version();

        // Track every known file id and verified blob file sizes for orphan & row-ref checks.
        let mut known_ids: HashSet<FileId> = HashSet::new();
        let mut verified_blobs: HashMap<FileId, FileRef> = HashMap::new();

        // 2. Verify all manifest-referenced files + committed uncheckpointed `.blb` files.
        // 2a. System file (.sys).
        if let Some(fref) = held.system.file {
            known_ids.insert(fref.id);
            self.verify_small_file(FileKind::System, fref, &mut report);
        }

        // 2b. Table files (.tbl full-state or LSM .run files).
        for (&tid, comp) in &held.tables {
            match comp {
                TableComponent::FullState(fs) => {
                    if let Some(fref) = fs.file {
                        known_ids.insert(fref.id);
                        self.verify_small_file(FileKind::Table, fref, &mut report);
                    }
                }
                TableComponent::Lsm(lsm) => {
                    let row_format = cat_snap
                        .catalog
                        .table_def(latest_ver, tid)
                        .map(crate::lsm::block_format)
                        .unwrap_or(BlockFormat::Entries);
                    for run in lsm.rows.levels.iter().flatten() {
                        known_ids.insert(run.file.id);
                        self.verify_run_file(tid, Tree::Rows, run, &row_format, &mut report);
                    }
                    for ix_entry in &lsm.indexes {
                        for run in ix_entry.tree.levels.iter().flatten() {
                            known_ids.insert(run.file.id);
                            self.verify_run_file(
                                tid,
                                Tree::Index(ix_entry.index),
                                run,
                                &BlockFormat::Entries,
                                &mut report,
                            );
                        }
                    }
                }
            }
        }

        // 2c. Legacy persisted derived (.idx).
        for (_, d) in held.persisted_derived() {
            known_ids.insert(d.file.id);
            self.verify_small_file(FileKind::Index, d.file, &mut report);
        }

        // 2d. Manifest-registered derived index segments (.seg: bitmap, JSON bitmap, FTS).
        for (&idx_id, entry) in &held.index_segments {
            for seg in entry.segments() {
                known_ids.insert(seg.file.id);
                self.verify_index_segment(idx_id, entry.family, seg, &mut report);
            }
        }

        // 2e. Out-of-row `.blb` files (manifest + committed pending-manifest).
        let mut all_blobs: BTreeMap<FileId, FileRef> =
            held.blobs.iter().map(|(&fid, e)| (fid, e.file)).collect();
        for e in self.blobs.all_entries() {
            all_blobs.entry(e.file.id).or_insert(e.file);
        }
        for (fid, fref) in all_blobs {
            known_ids.insert(fid);
            report.files_checked += 1;
            report.blobs_checked += 1;
            let name = file_name(fid, FileKind::Blob);
            match verify_blob_file_full(self.vfs.as_ref(), fref) {
                Ok((_, bytes)) => {
                    report.bytes_checked = report.bytes_checked.saturating_add(bytes);
                    verified_blobs.insert(fid, fref);
                }
                Err(Error::Io { message, .. }) => {
                    let kind = if !self.vfs.exists(&name).unwrap_or(true) {
                        VerifyFindingKind::BlobMissing
                    } else {
                        VerifyFindingKind::IoError
                    };
                    report.findings.push(VerifyFinding {
                        kind,
                        target: name,
                        detail: message,
                    });
                }
                Err(e) => {
                    let kind = if !self.vfs.exists(&name).unwrap_or(true) {
                        VerifyFindingKind::BlobMissing
                    } else {
                        VerifyFindingKind::BlobCorrupted
                    };
                    report.findings.push(VerifyFinding {
                        kind,
                        target: name,
                        detail: e.to_string(),
                    });
                }
            }
        }

        // 3. Verify retained WAL segments after `held.min_replay_from()`.
        self.verify_wal(held.min_replay_from(), &mut report);

        // 4. Orphan file check on disk.
        if options.check_orphans {
            self.verify_no_orphans(&known_ids, &transient_ids, &mut report);
        }

        drop(hold);
        drop(_blob_gc_hold);

        // 5. Cross-structure invariants in bounded memory.
        if options.check_cross_structures {
            self.verify_cross_structures(&verified_blobs, &mut report);
        }

        Ok(report)
    }

    /// Executes one incremental, bounded-memory background scrub step over up to
    /// `ScrubConfig::max_files_per_step` files, updating [`crate::EngineMetrics::scrub`] and emitting
    /// [`Event::ScrubCorruption`] on any detected corruption.
    ///
    /// Callable directly in `Maintenance::Manual` mode or driven automatically by
    /// `TaskName::Scrub` when `EngineConfig::scrub.enabled` is `true`.
    ///
    /// # Errors
    ///
    /// `Closed` after close, or `Poisoned` if the engine is already poisoned.
    pub fn scrub_step(&self) -> Result<ScrubReport> {
        let _gate = self.close.enter()?;
        if self.poisoned() {
            return Err(Error::Poisoned);
        }

        let _blob_gc_hold = self.blobs.acquire_gc_hold();
        let hold = lock_manifest(&self.checkpoint.manifest).0.hold();
        let held = hold.manifest();
        let max_files = self.config.scrub.max_files_per_step.max(1);
        let all_targets = self.build_scrub_queue(held);

        let batch: Vec<ScrubTarget> = {
            let mut cur = rizzdb_sync::sync::lock(&self.tasks.scrub.cursor);
            let live_names: HashSet<String> =
                all_targets.iter().map(ScrubTarget::display_name).collect();
            cur.scrubbed_in_cycle
                .retain(|name| live_names.contains(name));
            let mut unseen: Vec<ScrubTarget> = all_targets
                .iter()
                .filter(|t| !cur.scrubbed_in_cycle.contains(&t.display_name()))
                .cloned()
                .collect();
            if unseen.is_empty() && !all_targets.is_empty() {
                cur.scrubbed_in_cycle.clear();
                unseen = all_targets;
            }
            let take = unseen.len().min(max_files);
            let batch: Vec<ScrubTarget> = unseen.into_iter().take(take).collect();
            for target in &batch {
                cur.scrubbed_in_cycle.insert(target.display_name());
            }
            batch
        };

        let cat_snap = self.catalog_snapshot();
        let latest_ver = cat_snap.catalog.latest_catalog_version();
        let mut step_report = ScrubReport::default();

        for target in batch {
            let mut tmp = VerifyReport::default();
            match &target {
                ScrubTarget::Small(kind, fref) => {
                    self.verify_small_file(*kind, *fref, &mut tmp);
                }
                ScrubTarget::Run {
                    table,
                    tree,
                    run,
                    is_row_tree,
                } => {
                    let format = if *is_row_tree {
                        cat_snap
                            .catalog
                            .table_def(latest_ver, *table)
                            .map(crate::lsm::block_format)
                            .unwrap_or(BlockFormat::Entries)
                    } else {
                        BlockFormat::Entries
                    };
                    self.verify_run_file(*table, *tree, run, &format, &mut tmp);
                }
                ScrubTarget::IndexSeg { index, family, seg } => {
                    self.verify_index_segment(*index, *family, seg, &mut tmp);
                }
                ScrubTarget::Blob(fref) => {
                    let name = file_name(fref.id, FileKind::Blob);
                    tmp.files_checked += 1;
                    match verify_blob_file_full(self.vfs.as_ref(), *fref) {
                        Ok((_, bytes)) => tmp.bytes_checked += bytes,
                        Err(e) => tmp.findings.push(VerifyFinding {
                            kind: VerifyFindingKind::BlobCorrupted,
                            target: name,
                            detail: e.to_string(),
                        }),
                    }
                }
                ScrubTarget::WalSegment(name) => {
                    tmp.files_checked += 1;
                    match verify_wal_segment_file(self.vfs.as_ref(), name, false) {
                        Ok(bytes) => tmp.bytes_checked += bytes,
                        Err(e) => tmp.findings.push(VerifyFinding {
                            kind: VerifyFindingKind::WalCorrupted,
                            target: name.clone(),
                            detail: e.to_string(),
                        }),
                    }
                }
            }
            step_report.files_scrubbed += tmp.files_checked;
            step_report.bytes_scrubbed =
                step_report.bytes_scrubbed.saturating_add(tmp.bytes_checked);
            if !tmp.findings.is_empty() {
                for f in &tmp.findings {
                    self.send_event(&Event::ScrubCorruption {
                        file: f.target.clone(),
                        detail: f.detail.clone(),
                    });
                }
                step_report.findings.extend(tmp.findings);
            } else if tmp.files_checked == 0 {
                // Target may have been retired between queue build and step; ignore cleanly.
                let _ = target.display_name();
            }
        }

        drop(hold);
        drop(_blob_gc_hold);

        self.tasks.scrub.steps.fetch_add(1, Ordering::Relaxed);
        self.tasks
            .scrub
            .files_scrubbed
            .fetch_add(step_report.files_scrubbed, Ordering::Relaxed);
        self.tasks
            .scrub
            .bytes_scrubbed
            .fetch_add(step_report.bytes_scrubbed, Ordering::Relaxed);
        if !step_report.findings.is_empty() {
            self.tasks
                .scrub
                .corruption_count
                .fetch_add(step_report.findings.len() as u64, Ordering::Relaxed);
            self.tasks
                .scrub
                .last_step_ok
                .store(false, Ordering::Relaxed);
        } else {
            self.tasks.scrub.last_step_ok.store(true, Ordering::Relaxed);
        }

        // Compute next rate-limited due timestamp.
        let now = self.clock().now();
        let rate_delay = if self.config.scrub.bytes_per_sec > 0 && step_report.bytes_scrubbed > 0 {
            let nanos = u128::from(step_report.bytes_scrubbed).saturating_mul(1_000_000_000)
                / u128::from(self.config.scrub.bytes_per_sec);
            Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
        } else {
            Duration::ZERO
        };
        let pause = self.config.scrub.interval.max(rate_delay);
        {
            let mut cur = rizzdb_sync::sync::lock(&self.tasks.scrub.cursor);
            cur.last_end = Some(now);
            cur.next_due = Some(now.saturating_add(pause));
        }

        Ok(step_report)
    }

    /// Spawns the rate-limited background scrub task when `EngineConfig::scrub.enabled` is true.
    pub(crate) fn spawn_scrub_task(&self) {
        if !self.config.scrub.enabled {
            return;
        }
        let Some(executor) = &self.tasks.executor else {
            return;
        };
        {
            let now = self.clock().now();
            let mut cur = rizzdb_sync::sync::lock(&self.tasks.scrub.cursor);
            cur.last_end = Some(now);
            cur.next_due = Some(now.saturating_add(self.config.scrub.interval));
        }
        let weak = self.tasks.weak.clone();
        crate::spawn_into(&self.tasks.storage_tasks, StorageTask::Scrub, true, || {
            executor.spawn(
                TaskName::Scrub,
                Box::new(move || {
                    weak.upgrade().map_or(Step::Done, |e| {
                        e.guarded_step(TaskName::Scrub, |seen| {
                            let step = e.scrub_task_step();
                            e.note_step(TaskName::Scrub, step, false, seen);
                            step
                        })
                    })
                }),
            )
        });
    }

    fn scrub_task_step(&self) -> Step {
        let Ok(_gate) = self.close.enter() else {
            return Step::Done;
        };
        if self.poisoned() {
            return Step::Done;
        }
        let due = rizzdb_sync::sync::lock(&self.tasks.scrub.cursor).next_due;
        if let Some(due) = due
            && self.clock().now() < due
        {
            self.wake_task_at(StorageTask::Scrub, Some(due));
            return Step::Idle;
        }
        match self.scrub_step() {
            Ok(_) => {
                let next_due = rizzdb_sync::sync::lock(&self.tasks.scrub.cursor).next_due;
                if let Some(due) = next_due {
                    self.wake_task_at(StorageTask::Scrub, Some(due));
                }
                Step::Idle
            }
            Err(Error::Closed | Error::Poisoned) => Step::Done,
            Err(_) => Step::Idle,
        }
    }

    fn build_scrub_queue(&self, held: &ManifestV2) -> Vec<ScrubTarget> {
        let mut q = Vec::new();
        if let Some(fref) = held.system.file {
            q.push(ScrubTarget::Small(FileKind::System, fref));
        }
        for (&tid, comp) in &held.tables {
            match comp {
                TableComponent::FullState(fs) => {
                    if let Some(fref) = fs.file {
                        q.push(ScrubTarget::Small(FileKind::Table, fref));
                    }
                }
                TableComponent::Lsm(lsm) => {
                    for run in lsm.rows.levels.iter().flatten() {
                        q.push(ScrubTarget::Run {
                            table: tid,
                            tree: Tree::Rows,
                            run: run.clone(),
                            is_row_tree: true,
                        });
                    }
                    for ix in &lsm.indexes {
                        for run in ix.tree.levels.iter().flatten() {
                            q.push(ScrubTarget::Run {
                                table: tid,
                                tree: Tree::Index(ix.index),
                                run: run.clone(),
                                is_row_tree: false,
                            });
                        }
                    }
                }
            }
        }
        for (_, d) in held.persisted_derived() {
            q.push(ScrubTarget::Small(FileKind::Index, d.file));
        }
        for (&idx_id, entry) in &held.index_segments {
            for seg in entry.segments() {
                q.push(ScrubTarget::IndexSeg {
                    index: idx_id,
                    family: entry.family,
                    seg: *seg,
                });
            }
        }
        let mut seen_blobs: HashSet<FileId> = HashSet::new();
        for (&fid, e) in &held.blobs {
            if seen_blobs.insert(fid) {
                q.push(ScrubTarget::Blob(e.file));
            }
        }
        for e in self.blobs.all_entries() {
            if seen_blobs.insert(e.file.id) {
                q.push(ScrubTarget::Blob(e.file));
            }
        }
        if let Ok(segs) = list_segments(self.vfs.as_ref()) {
            // Scrub all sealed (non-final) WAL segments.
            if segs.len() > 1 {
                for (_, name) in &segs[..segs.len() - 1] {
                    q.push(ScrubTarget::WalSegment(name.clone()));
                }
            }
        }
        q
    }

    fn verify_manifest_on_disk(&self, held: &ManifestV2, report: &mut VerifyReport) {
        let name = manifest_name(held.n);
        let rf = match self.vfs.open_read(&name) {
            Ok(f) => f,
            Err(e) => {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::ManifestCorrupted,
                    target: name,
                    detail: format!("cannot open active manifest: {e}"),
                });
                return;
            }
        };
        let len = match rf.len() {
            Ok(l) => l,
            Err(e) => {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IoError,
                    target: name,
                    detail: e.to_string(),
                });
                return;
            }
        };
        if len > MAX_MANIFEST_LEN as u64 {
            report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::ManifestCorrupted,
                target: name,
                detail: format!("manifest length {len} exceeds MAX_MANIFEST_LEN"),
            });
            return;
        }
        let bytes = match rf.read_at(0, len as usize) {
            Ok(b) => b,
            Err(e) => {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IoError,
                    target: name,
                    detail: e.to_string(),
                });
                return;
            }
        };
        report.bytes_checked = report.bytes_checked.saturating_add(len);
        match ManifestV2::decode_checked(&name, &bytes) {
            Ok(decoded) => {
                if decoded.n != held.n {
                    report.findings.push(VerifyFinding {
                        kind: VerifyFindingKind::ManifestCorrupted,
                        target: name,
                        detail: format!("decoded manifest number {} != {}", decoded.n, held.n),
                    });
                }
            }
            Err(reason) => {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::ManifestCorrupted,
                    target: name,
                    detail: reason,
                });
            }
        }
    }

    fn verify_small_file(&self, kind: FileKind, fref: FileRef, report: &mut VerifyReport) {
        let name = file_name(fref.id, kind);
        report.files_checked += 1;
        let res = self.vfs.list().and_then(|mut names| {
            names.sort();
            open_small_file(self.vfs.as_ref(), &names, kind, &fref)?.read_body()
        });
        match res {
            Ok(_) => {
                report.bytes_checked = report.bytes_checked.saturating_add(fref.len);
            }
            Err(e) => {
                let finding_kind = if !self.vfs.exists(&name).unwrap_or(true) {
                    VerifyFindingKind::FileMissing
                } else {
                    VerifyFindingKind::FileCorrupted
                };
                report.findings.push(VerifyFinding {
                    kind: finding_kind,
                    target: name,
                    detail: e.to_string(),
                });
            }
        }
    }

    fn verify_run_file(
        &self,
        table: TableId,
        tree: Tree,
        run: &rizzdb_log::manifest::RunRef,
        format: &BlockFormat,
        report: &mut VerifyReport,
    ) {
        let name = file_name(run.file.id, FileKind::Run);
        report.files_checked += 1;
        match RunHandle::open_format(self.vfs.as_ref(), run, tree, table, format) {
            Ok(handle) => match handle.verify_all_blocks() {
                Ok(bytes) => {
                    report.bytes_checked = report.bytes_checked.saturating_add(bytes);
                }
                Err(e) => report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::FileCorrupted,
                    target: name,
                    detail: e.to_string(),
                }),
            },
            Err(e) => {
                let finding_kind = if !self.vfs.exists(&name).unwrap_or(true) {
                    VerifyFindingKind::FileMissing
                } else {
                    VerifyFindingKind::FileCorrupted
                };
                report.findings.push(VerifyFinding {
                    kind: finding_kind,
                    target: name,
                    detail: e.to_string(),
                });
            }
        }
    }

    fn verify_index_segment(
        &self,
        index_id: IndexId,
        family: IndexSegmentFamily,
        seg: &rizzdb_log::manifest::IndexSegmentRef,
        report: &mut VerifyReport,
    ) {
        let name = file_name(seg.file.id, FileKind::IndexSegment);
        report.files_checked += 1;

        let cat_snap = self.catalog_snapshot();
        let ver = cat_snap.catalog.latest_catalog_version();
        let idx_def = cat_snap.catalog.index_def(ver, index_id).ok().cloned();

        let res: Result<u64> = match (family, idx_def) {
            (IndexSegmentFamily::Bitmap, Some(def)) => {
                if let (IndexKind::Bitmap { columns }, Ok(tdef)) =
                    (&def.kind, cat_snap.catalog.table_def(ver, def.table))
                {
                    let positions: Vec<PositionHeader> = columns
                        .iter()
                        .map(|c| PositionHeader {
                            column: c.column,
                            data_type: tdef.columns[c.column.index()].data_type,
                            bands: c.bands.clone(),
                        })
                        .collect();
                    let expect = BitmapSegmentExpect { def, positions };
                    BitmapSegmentReader::open_uncached(self.vfs.as_ref(), seg, &expect)
                        .and_then(|r| r.verify_all_blocks())
                } else {
                    self.verify_seg_envelope_only(seg)
                }
            }
            (IndexSegmentFamily::JsonBitmap, Some(def)) => {
                if let IndexKind::JsonBitmap { column } = def.kind {
                    let expect = JsonSegmentExpect {
                        index: def.id,
                        table: def.table,
                        column,
                        is_base: seg.is_base,
                    };
                    JsonBitmapSegmentReader::open_uncached(self.vfs.as_ref(), seg, &expect)
                        .and_then(|r| r.verify_all_blocks())
                } else {
                    self.verify_seg_envelope_only(seg)
                }
            }
            (IndexSegmentFamily::Fulltext, Some(def)) => {
                if let IndexKind::Fulltext { columns } = &def.kind {
                    let expect = FtsSegmentExpect {
                        index: def.id,
                        table: def.table,
                        columns: columns.clone(),
                        is_base: seg.is_base,
                    };
                    FtsSegmentReader::open_uncached(self.vfs.as_ref(), seg, &expect)
                        .and_then(|r| r.verify_all_blocks())
                } else {
                    self.verify_seg_envelope_only(seg)
                }
            }
            (_, None) => self.verify_seg_envelope_only(seg),
        };

        match res {
            Ok(bytes) => {
                report.bytes_checked = report.bytes_checked.saturating_add(bytes);
            }
            Err(e) => {
                let finding_kind = if !self.vfs.exists(&name).unwrap_or(true) {
                    VerifyFindingKind::FileMissing
                } else {
                    VerifyFindingKind::FileCorrupted
                };
                report.findings.push(VerifyFinding {
                    kind: finding_kind,
                    target: name,
                    detail: e.to_string(),
                });
            }
        }
    }

    fn verify_seg_envelope_only(&self, seg: &rizzdb_log::manifest::IndexSegmentRef) -> Result<u64> {
        let name = file_name(seg.file.id, FileKind::IndexSegment);
        let rf = self.vfs.open_read(&name)?;
        let len = rf.len()?;
        if len != seg.file.len || len < 16 {
            return Err(Error::CheckpointCorrupted {
                file: name,
                reason: format!("segment length {len} != manifest {}", seg.file.len),
            });
        }
        let magic = rf.read_at(0, 8)?;
        if magic != FileKind::IndexSegment.magic() {
            return Err(Error::CheckpointCorrupted {
                file: name,
                reason: "segment magic mismatch".to_owned(),
            });
        }
        Ok(len)
    }

    fn verify_wal(&self, min_replay_from: Timestamp, report: &mut VerifyReport) {
        match verify_wal_segments(self.vfs.as_ref(), min_replay_from, true) {
            Ok((segs, bytes)) => {
                report.wal_segments_checked += segs;
                report.bytes_checked = report.bytes_checked.saturating_add(bytes);
            }
            Err(e) => {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::WalCorrupted,
                    target: "wal".to_owned(),
                    detail: e.to_string(),
                });
            }
        }
        // Also independently verify every WAL segment file whose header/frames might be skipped
        // by `after = min_replay_from` (e.g. a segment covering `min_replay_from` itself).
        if let Ok(all_segs) = list_segments(self.vfs.as_ref()) {
            for (_, name) in all_segs {
                if let Err(e) = verify_wal_segment_file(self.vfs.as_ref(), &name, false) {
                    // Avoid duplicate reporting if already flagged.
                    if !report
                        .findings
                        .iter()
                        .any(|f| f.kind == VerifyFindingKind::WalCorrupted && f.target == name)
                    {
                        report.findings.push(VerifyFinding {
                            kind: VerifyFindingKind::WalCorrupted,
                            target: name,
                            detail: e.to_string(),
                        });
                    }
                }
            }
        }
    }

    fn verify_no_orphans(
        &self,
        known_ids: &HashSet<FileId>,
        transient_ids: &HashSet<FileId>,
        report: &mut VerifyReport,
    ) {
        let names = match self.vfs.list() {
            Ok(n) => n,
            Err(e) => {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IoError,
                    target: "vfs.list".to_owned(),
                    detail: e.to_string(),
                });
                return;
            }
        };
        // Snapshot the session's active allocation window and latest manifest/transient sets
        // AFTER `vfs.list()` so concurrent background flushes/compactions allocated before or
        // during the directory listing are never falsely flagged as orphans (`ADR-0018`, `ADR-0092`).
        let (session_first_id, allocated_next_id, latest_transient, latest_known) = {
            let (cp, _rank) = lock_manifest(&self.checkpoint.manifest);
            let latest_known: HashSet<FileId> = cp.current().files().map(|(_, f)| f.id).collect();
            (
                cp.session_first_id(),
                cp.allocated_next_id(),
                cp.transient_file_ids(),
                latest_known,
            )
        };
        for name in names {
            let Some((fid, kind)) = parse_file_name(&name) else {
                continue;
            };
            if known_ids.contains(&fid)
                || transient_ids.contains(&fid)
                || latest_known.contains(&fid)
                || latest_transient.contains(&fid)
            {
                continue;
            }
            // IDs in `[session_first_id, allocated_next_id)` may belong to concurrent in-flight
            // writes/flushes/compactions not yet installed in the manifest. Any unreferenced ID
            // strictly below `session_first_id` or at/above `allocated_next_id` is an orphan.
            if fid < session_first_id || fid >= allocated_next_id {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::OrphanFile,
                    target: name,
                    detail: format!(
                        "unreferenced {:?} file (id={}) not in manifest, committed blobs, or retire queue",
                        kind,
                        fid.get()
                    ),
                });
            }
        }
    }

    fn verify_cross_structures(
        &self,
        verified_blobs: &HashMap<FileId, FileRef>,
        report: &mut VerifyReport,
    ) {
        let ro = self.begin_read_only();
        let mut tables = ro.live_tables();
        tables.sort_by_key(|t| t.id);

        for table_def in &tables {
            report.tables_checked += 1;
            let mut indexes = ro.indexes_of(table_def.id);
            indexes.sort_by_key(|d| d.id);

            let ordered_ixs: Vec<(&IndexDef, Vec<KeyIndexColumn>, bool)> = indexes
                .iter()
                .filter_map(|ix| {
                    let IndexKind::Ordered {
                        columns,
                        unique,
                        desc,
                    } = &ix.kind
                    else {
                        return None;
                    };
                    if !ro.index_readable(ix.id) {
                        return None;
                    }
                    let key_cols: Vec<KeyIndexColumn> = columns
                        .iter()
                        .enumerate()
                        .map(|(pos, cid)| {
                            let cdef = &table_def.columns[cid.index()];
                            KeyIndexColumn {
                                data_type: cdef.data_type,
                                nullable: cdef.nullable,
                                desc: desc.get(pos).copied().unwrap_or(false),
                            }
                        })
                        .collect();
                    Some((ix, key_cols, *unique))
                })
                .collect();

            // Bounded sample accumulators (<= 32 keys per index) for bitmap/JSON/FTS verification.
            const MAX_SAMPLES: usize = 32;
            let bitmap_ixs: Vec<&IndexDef> = indexes
                .iter()
                .filter(|ix| matches!(ix.kind, IndexKind::Bitmap { .. }))
                .collect();
            let json_ixs: Vec<(&IndexDef, ColumnId)> = indexes
                .iter()
                .filter_map(|ix| match ix.kind {
                    IndexKind::JsonBitmap { column } => Some((ix, column)),
                    _ => None,
                })
                .collect();
            let fts_ixs: Vec<(&IndexDef, &[ColumnId])> = indexes
                .iter()
                .filter_map(|ix| match &ix.kind {
                    IndexKind::Fulltext { columns } => Some((ix, columns.as_slice())),
                    _ => None,
                })
                .collect();

            // Sample counts per bitmap index (first column value -> row count).
            let mut bitmap_samples: Vec<BTreeMap<Value, usize>> =
                vec![BTreeMap::new(); bitmap_ixs.len()];
            // Sample counts per JSON bitmap index ((path, scalar value) -> row count).
            let mut json_samples: Vec<BTreeMap<(String, Value), usize>> =
                vec![BTreeMap::new(); json_ixs.len()];
            // Sample counts per FTS index (term -> matching doc count).
            let mut fts_samples: Vec<BTreeMap<String, usize>> =
                vec![BTreeMap::new(); fts_ixs.len()];

            let mut table_row_count = 0u64;
            let scan_res = ro.scan_chunks(table_def.id, |chunk: Vec<(RowId, Row)>| {
                for (rid, row) in &chunk {
                    table_row_count += 1;

                    // 1. Out-of-row `.blb` reference checks (note: `scan_chunks` resolves blobs
                    //    transparently via `BlobReader`, so any missing/corrupt blob referenced
                    //    by a live row already surfaces as a scan error; we also check any raw
                    //    `BlobRef` still attached on `row`).
                    for &(_, kind, bref) in row.blobs() {
                        let fid = FileId(bref.file_id);
                        let bname = file_name(fid, FileKind::Blob);
                        match verified_blobs.get(&fid) {
                            None => report.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::BlobMissing,
                                target: bname,
                                detail: format!(
                                    "table {} row {:?} references unregistered blob file {}",
                                    table_def.name, rid, bref.file_id
                                ),
                            }),
                            Some(fref) => {
                                if bref.offset.saturating_add(u64::from(bref.len)) > fref.len {
                                    report.findings.push(VerifyFinding {
                                        kind: VerifyFindingKind::BlobCorrupted,
                                        target: bname,
                                        detail: format!(
                                            "table {} row {:?} blob ref offset={} len={} exceeds file len {}",
                                            table_def.name, rid, bref.offset, bref.len, fref.len
                                        ),
                                    });
                                } else if let Err(e) =
                                    rizzdb_log::blob::read_blob(self.vfs.as_ref(), kind, bref)
                                {
                                    report.findings.push(VerifyFinding {
                                        kind: VerifyFindingKind::BlobCorrupted,
                                        target: bname,
                                        detail: e.to_string(),
                                    });
                                }
                            }
                        }
                    }

                    // 2. Ordered index forward presence & uniqueness check (O(1) RAM per row).
                    for (ix, key_cols, unique) in &ordered_ixs {
                        let IndexKind::Ordered { columns, .. } = &ix.kind else {
                            continue;
                        };
                        let tuple: Vec<Value> = columns
                            .iter()
                            .map(|c| row.slot(table_def, *c).clone())
                            .collect();
                        match Key::encode_index(key_cols, &tuple, *rid) {
                            Ok(exact_key) => {
                                let exact_range = KeyRange {
                                    lower: std::ops::Bound::Included(exact_key.clone()),
                                    upper: std::ops::Bound::Included(exact_key),
                                };
                                match ro.index_entries(ix.id, &exact_range, Some(2))
                                {
                                    Ok(entries) => {
                                        if entries.len() != 1
                                            || entries[0].1 != *rid
                                            || entries[0].0 != tuple
                                        {
                                            report.findings.push(VerifyFinding {
                                                kind: VerifyFindingKind::IndexMismatch,
                                                target: format!("{}.{}", table_def.name, ix.name),
                                                detail: format!(
                                                    "row {:?} missing or mismatched in ordered index (got {} entries)",
                                                    rid,
                                                    entries.len()
                                                ),
                                            });
                                        }
                                    }
                                    Err(e) => report.findings.push(VerifyFinding {
                                        kind: VerifyFindingKind::IndexMismatch,
                                        target: format!("{}.{}", table_def.name, ix.name),
                                        detail: format!("ordered index probe failed: {e}"),
                                    }),
                                }
                            }
                            Err(e) => report.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::IndexMismatch,
                                target: format!("{}.{}", table_def.name, ix.name),
                                detail: format!("failed to encode index key for row {:?}: {e}", rid),
                            }),
                        }

                        if *unique
                            && tuple.iter().all(|v| !matches!(v, Value::Null))
                            && let (Ok(lo), Ok(hi)) = (
                                Key::encode_index(key_cols, &tuple, RowId::new(0)),
                                Key::encode_index(key_cols, &tuple, RowId::new(u64::MAX)),
                            )
                        {
                            let range = KeyRange {
                                lower: std::ops::Bound::Included(lo),
                                upper: std::ops::Bound::Included(hi),
                            };
                            match ro.index_range_count(ix.id, &range) {
                                Ok(cnt) if cnt != 1 => {
                                    report.findings.push(VerifyFinding {
                                        kind: VerifyFindingKind::IndexMismatch,
                                        target: format!("{}.{}", table_def.name, ix.name),
                                        detail: format!(
                                            "unique index count for row {:?} is {cnt}, expected 1",
                                            rid
                                        ),
                                    });
                                }
                                Err(e) => report.findings.push(VerifyFinding {
                                    kind: VerifyFindingKind::IndexMismatch,
                                    target: format!("{}.{}", table_def.name, ix.name),
                                    detail: format!("unique index range count failed: {e}"),
                                }),
                                Ok(_) => {}
                            }
                        }
                    }

                    // 3. Bounded samples for bitmap indexes.
                    for (bi, ix) in bitmap_ixs.iter().enumerate() {
                        if let IndexKind::Bitmap { columns } = &ix.kind
                            && let Some(first_col) = columns.first()
                            && first_col.bands.is_none()
                        {
                            let val = row.slot(table_def, first_col.column);
                            if !matches!(val, Value::Null) {
                                if let Some(cnt) = bitmap_samples[bi].get_mut(val) {
                                    *cnt += 1;
                                } else if bitmap_samples[bi].len() < MAX_SAMPLES {
                                    bitmap_samples[bi].insert(val.clone(), 1);
                                }
                            }
                        }
                    }

                    // 4. Bounded samples for JSON bitmap indexes.
                    for (ji, (_, col_id)) in json_ixs.iter().enumerate() {
                        if let Value::Json(j) = row.slot(table_def, *col_id)
                            && let Ok(scalars) = json_flatten_scalars(j, MAX_JSON_FLATTEN_DEPTH)
                        {
                            let mut seen_in_row: HashSet<(String, Value)> = HashSet::new();
                            for (path, sv) in scalars {
                                let key = (path, sv);
                                if seen_in_row.insert(key.clone()) {
                                    if let Some(cnt) = json_samples[ji].get_mut(&key) {
                                        *cnt += 1;
                                    } else if json_samples[ji].len() < MAX_SAMPLES {
                                        json_samples[ji].insert(key, 1);
                                    }
                                }
                            }
                        }
                    }

                    // 5. Bounded samples for FTS indexes.
                    for (fi, (_, cols)) in fts_ixs.iter().enumerate() {
                        let mut seen_terms: HashSet<String> = HashSet::new();
                        for &cid in *cols {
                            if let Value::Text(s) = row.slot(table_def, cid) {
                                for tok in tokenize(s, false) {
                                    if seen_terms.insert(tok.clone()) {
                                        if let Some(cnt) = fts_samples[fi].get_mut(&tok) {
                                            *cnt += 1;
                                        } else if fts_samples[fi].len() < MAX_SAMPLES {
                                            fts_samples[fi].insert(tok, 1);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(true)
            });

            if let Err(e) = scan_res {
                let kind = match &e {
                    Error::CheckpointCorrupted { file, .. } if file.ends_with(".blb") => {
                        VerifyFindingKind::BlobCorrupted
                    }
                    Error::StorageCorrupted { .. } | Error::CheckpointCorrupted { .. } => {
                        VerifyFindingKind::FileCorrupted
                    }
                    _ => VerifyFindingKind::IoError,
                };
                report.findings.push(VerifyFinding {
                    kind,
                    target: table_def.name.clone(),
                    detail: format!("table scan failed: {e}"),
                });
                continue;
            }

            // Reverse count check for ordered indexes (pigeonhole: forward match + exact count
            // proves zero missing AND zero dangling entries).
            for (ix, _, _) in &ordered_ixs {
                report.indexes_checked += 1;
                match ro.index_range_count(ix.id, &KeyRange::all()) {
                    Ok(got) if got != table_row_count => {
                        report.findings.push(VerifyFinding {
                            kind: VerifyFindingKind::IndexMismatch,
                            target: format!("{}.{}", table_def.name, ix.name),
                            detail: format!(
                                "ordered index entry count {got} != table row count {table_row_count}"
                            ),
                        });
                    }
                    Err(e) => report.findings.push(VerifyFinding {
                        kind: VerifyFindingKind::IndexMismatch,
                        target: format!("{}.{}", table_def.name, ix.name),
                        detail: format!("ordered index count failed: {e}"),
                    }),
                    Ok(_) => {}
                }
            }

            // Verify ready bitmap indexes against table_row_count + sampled exact value counts.
            for (bi, ix) in bitmap_ixs.iter().enumerate() {
                report.indexes_checked += 1;
                let IndexKind::Bitmap { columns } = &ix.kind else {
                    continue;
                };
                if !columns.is_empty() {
                    let req = FacetRequest {
                        table: table_def.id,
                        rows: None,
                        rows_not: None,
                        filters: Vec::new(),
                        selections: Vec::new(),
                        counts: vec![IndexColumn {
                            index: ix.id,
                            position: 0,
                        }],
                    };
                    match ro.facet_counts_filtered(&req) {
                        Ok(fc) => {
                            if fc.matched as u64 != table_row_count {
                                report.findings.push(VerifyFinding {
                                    kind: VerifyFindingKind::IndexMismatch,
                                    target: format!("{}.{}", table_def.name, ix.name),
                                    detail: format!(
                                        "bitmap index matched {} != table row count {table_row_count}",
                                        fc.matched
                                    ),
                                });
                            }
                            if let Some(col_counts) = fc.columns.first() {
                                let map: BTreeMap<&Value, usize> =
                                    col_counts.iter().map(|(v, n)| (v, *n)).collect();
                                for (sample_val, want_cnt) in &bitmap_samples[bi] {
                                    let got_cnt = map.get(sample_val).copied().unwrap_or(0);
                                    if got_cnt != *want_cnt {
                                        report.findings.push(VerifyFinding {
                                            kind: VerifyFindingKind::IndexMismatch,
                                            target: format!("{}.{}", table_def.name, ix.name),
                                            detail: format!(
                                                "bitmap count for {sample_val:?} is {got_cnt}, expected {want_cnt}"
                                            ),
                                        });
                                    }
                                }
                            }
                        }
                        Err(e) => report.findings.push(VerifyFinding {
                            kind: VerifyFindingKind::IndexMismatch,
                            target: format!("{}.{}", table_def.name, ix.name),
                            detail: format!("bitmap facet check failed: {e}"),
                        }),
                    }
                }
            }

            // Verify JSON bitmap indexes against table_row_count + sampled scalar predicates.
            for (ji, (ix, _)) in json_ixs.iter().enumerate() {
                report.indexes_checked += 1;
                match ro.json_bitmap_eval(ix.id, &[]) {
                    Ok(all_cands) => {
                        if all_cands.len() != table_row_count {
                            report.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::IndexMismatch,
                                target: format!("{}.{}", table_def.name, ix.name),
                                detail: format!(
                                    "JSON bitmap live doc count {} != table row count {table_row_count}",
                                    all_cands.len()
                                ),
                            });
                        }
                    }
                    Err(e) => report.findings.push(VerifyFinding {
                        kind: VerifyFindingKind::IndexMismatch,
                        target: format!("{}.{}", table_def.name, ix.name),
                        detail: format!("JSON bitmap eval failed: {e}"),
                    }),
                }
                for ((path, sv), want_cnt) in &json_samples[ji] {
                    let pred = [JsonBitmapPred::Values {
                        path: path.as_str(),
                        values: std::slice::from_ref(sv),
                    }];
                    match ro.json_bitmap_eval(ix.id, &pred) {
                        Ok(cands) if cands.len() != *want_cnt as u64 => {
                            report.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::IndexMismatch,
                                target: format!("{}.{}", table_def.name, ix.name),
                                detail: format!(
                                    "JSON bitmap count for {path}={sv:?} is {}, expected {want_cnt}",
                                    cands.len()
                                ),
                            });
                        }
                        Err(e) => report.findings.push(VerifyFinding {
                            kind: VerifyFindingKind::IndexMismatch,
                            target: format!("{}.{}", table_def.name, ix.name),
                            detail: format!("JSON bitmap sample eval failed: {e}"),
                        }),
                        Ok(_) => {}
                    }
                }
            }

            // Verify FTS indexes against sampled term document counts.
            for (fi, (ix, _)) in fts_ixs.iter().enumerate() {
                report.indexes_checked += 1;
                for (term, want_cnt) in &fts_samples[fi] {
                    match ro.fts_search(&ix.name, term, None, want_cnt.saturating_add(4)) {
                        Ok(hits) if hits.ids.len() != *want_cnt => {
                            report.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::IndexMismatch,
                                target: format!("{}.{}", table_def.name, ix.name),
                                detail: format!(
                                    "FTS hit count for term {term:?} is {}, expected {want_cnt}",
                                    hits.ids.len()
                                ),
                            });
                        }
                        Err(e) => report.findings.push(VerifyFinding {
                            kind: VerifyFindingKind::IndexMismatch,
                            target: format!("{}.{}", table_def.name, ix.name),
                            detail: format!("FTS search failed: {e}"),
                        }),
                        Ok(_) => {}
                    }
                }
            }
        }
    }
}
