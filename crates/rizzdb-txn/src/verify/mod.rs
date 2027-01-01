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

use rizzdb_core::{FxMap, FxSet};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use rizzdb_core::{Error, IndexId, Result, TableId};
use rizzdb_log::RecoveryReport;
use rizzdb_log::checkpoint::FileHold;
use rizzdb_log::files::{FileId, FileKind, FileRef, file_name, parse_file_name};
use rizzdb_log::manifest::{IndexSegmentFamily, TableComponent};
use rizzdb_log::wal::{list_segments, verify_wal_segment_file_cancellable};
use rizzdb_lsm::Tree;
use rizzdb_lsm::colblock::BlockFormat;

use crate::authority::lock_manifest;
use crate::clock::MonoTime;
use crate::events::Event;
use crate::stats::ScrubMetrics;
use crate::{EngineInner, Step, StorageTask, TaskName};

mod cross;
mod offline;
use offline::*;
/// Options controlling [`EngineInner::verify`] and [`crate::Engine::verify_offline`].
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

/// Category of an integrity finding reported by [`EngineInner::verify`],
/// [`crate::Engine::verify_offline`], or [`EngineInner::scrub_step`].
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

/// One integrity finding discovered by [`EngineInner::verify`], [`crate::Engine::verify_offline`], or
/// [`EngineInner::scrub_step`].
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

/// Summary report returned by [`EngineInner::verify`] and [`crate::Engine::verify_offline`].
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
    /// Simulated in-memory recovery diagnostics from [`crate::Engine::verify_offline`] (`None` for
    /// online [`EngineInner::verify`], `docs/internals/storage-and-wal.md`).
    pub recovery: Option<RecoveryReport>,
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

/// Single-authority classification of errors encountered during verification or scrubbing.
///
/// - `Abort`: operational/resource/cancellation aborts (`QueryCancelled`, `MemoryBudgetExceeded`,
///   `Closed`, `Poisoned`) that must propagate as `Err` rather than being recorded as corruption.
/// - `Io`: underlying VFS I/O errors (`Error::Io`) that prevent completing a check (mapped to
///   `FileMissing`/`BlobMissing` if the target is genuinely absent on disk, else `IoError` and
///   never `FileCorrupted` or `Event::ScrubCorruption`).
/// - `Corruption`: checksum, framing, magic, format, or structural errors indicating corruption.
pub(super) enum VerifyErrorClass {
    Abort(Error),
    Io(Error),
    Corruption(Error),
}

pub(super) fn classify_verify_err(err: Error) -> VerifyErrorClass {
    match err.recovery_class() {
        rizzdb_core::ErrorRecoveryClass::CancelledOrBudget
        | rizzdb_core::ErrorRecoveryClass::SnapshotOrClosed => VerifyErrorClass::Abort(err),
        rizzdb_core::ErrorRecoveryClass::Io => VerifyErrorClass::Io(err),
        rizzdb_core::ErrorRecoveryClass::Other => VerifyErrorClass::Corruption(err),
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
    scrubbed_in_cycle: FxSet<String>,
    last_end: Option<MonoTime>,
    next_due: Option<MonoTime>,
}

/// Leaf-locked incremental background scrub state and atomic metrics on [`EngineInner`].
pub(crate) struct ScrubState {
    cursor: rizzdb_sync::locks::RankedMutex<ScrubCursor, { rizzdb_sync::locks::rank::LEAF }>,
    steps: AtomicU64,
    files_scrubbed: AtomicU64,
    bytes_scrubbed: AtomicU64,
    corruption_count: AtomicU64,
    last_step_ok: AtomicBool,
}

impl Default for ScrubState {
    fn default() -> Self {
        Self {
            cursor: rizzdb_sync::locks::RankedMutex::new(ScrubCursor::default()),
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

/// Outcome of file-level `.blb` verification, distinguishing transient I/O errors from missing
/// or corrupted blob files so cross-structure verification never fabricates `BlobMissing` after
/// an `IoError` (`docs/internals/storage-and-wal.md`).
#[derive(Clone, Copy, Debug)]
pub(super) enum VerifiedBlob {
    Ok(FileRef),
    IoError,
}

/// Single-authority cooperative cancellation and engine-close check threaded through every
/// verification phase (`docs/internals/storage-and-wal.md`, `ADR-0110`).
#[derive(Clone, Copy)]
pub(super) struct VerifyCtx<'a> {
    cancel: Option<&'a std::sync::atomic::AtomicBool>,
    cancel_mirror: Option<&'a std::sync::atomic::AtomicBool>,
    check_cancel: Option<&'a (dyn Fn() -> Result<()> + Send + Sync)>,
    close: Option<&'a crate::close::CloseState>,
    #[cfg(feature = "testing")]
    failpoint: Option<&'a rizzdb_core::ctx::OnIndexFailpoint>,
}

impl<'a> VerifyCtx<'a> {
    pub(super) fn online(
        cancel: Option<&'a std::sync::atomic::AtomicBool>,
        cancel_mirror: Option<&'a std::sync::atomic::AtomicBool>,
        close: &'a crate::close::CloseState,
    ) -> Self {
        Self {
            cancel,
            cancel_mirror,
            check_cancel: None,
            close: Some(close),
            #[cfg(feature = "testing")]
            failpoint: None,
        }
    }

    pub(super) fn with_check_cancel(
        mut self,
        check_cancel: Option<&'a (dyn Fn() -> Result<()> + Send + Sync)>,
    ) -> Self {
        self.check_cancel = check_cancel;
        self
    }

    #[cfg(feature = "testing")]
    pub(super) fn with_failpoint(
        mut self,
        failpoint: Option<&'a rizzdb_core::ctx::OnIndexFailpoint>,
    ) -> Self {
        self.failpoint = failpoint;
        self
    }

    #[cfg(test)]
    pub(super) const fn offline() -> Self {
        Self::offline_cancellable(None)
    }

    pub(super) const fn offline_cancellable(
        cancel: Option<&'a std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            cancel,
            cancel_mirror: None,
            check_cancel: None,
            close: None,
            #[cfg(feature = "testing")]
            failpoint: None,
        }
    }

    pub(super) fn check(self) -> Result<()> {
        if let Some(close) = self.close {
            close.check()?;
        }
        #[cfg(feature = "testing")]
        if self.failpoint.is_some_and(|fp| fp.step()) {
            if let Some(mirror) = self.cancel_mirror {
                mirror.store(true, std::sync::atomic::Ordering::Release);
            }
            return Err(Error::query_cancelled(
                rizzdb_core::CancelKind::UserRequest,
                "verify cancelled",
            ));
        }
        if let Some(check_cancel) = self.check_cancel {
            check_cancel()?;
        }
        if self
            .cancel
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
        {
            if let Some(check_cancel) = self.check_cancel {
                check_cancel()?;
            }
            if let Some(mirror) = self.cancel_mirror {
                mirror.store(true, std::sync::atomic::Ordering::Release);
            }
            return Err(Error::query_cancelled(
                rizzdb_core::CancelKind::UserRequest,
                "verify cancelled",
            ));
        }
        Ok(())
    }
}

struct VerifyResources {
    memory: std::sync::Arc<rizzdb_core::MemoryManager>,
    held: std::sync::atomic::AtomicU64,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    check_cancel: Option<std::sync::Arc<dyn Fn() -> Result<()> + Send + Sync>>,
    closed: Option<std::sync::Arc<rizzdb_sync::sync::AtomicBool>>,
    #[cfg(feature = "testing")]
    failpoint: Option<std::sync::Arc<rizzdb_core::ctx::OnIndexFailpoint>>,
    weak: std::sync::Weak<Self>,
}

impl VerifyResources {
    fn try_claim_atomic(&self, bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let delta = bytes as u64;
        if !self
            .memory
            .try_claim_bounded(rizzdb_core::MemoryClass::MaintenanceRecovery, delta)
        {
            return false;
        }
        self.held
            .fetch_add(delta, std::sync::atomic::Ordering::Relaxed);
        true
    }

    fn release_atomic(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let delta = bytes as u64;
        let mut cur = self.held.load(std::sync::atomic::Ordering::Relaxed);
        let released = loop {
            let take = cur.min(delta);
            if take == 0 {
                return;
            }
            match self.held.compare_exchange_weak(
                cur,
                cur - take,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => break take,
                Err(actual) => cur = actual,
            }
        };
        self.memory
            .sub_bytes(rizzdb_core::MemoryClass::MaintenanceRecovery, released);
    }
}

impl Drop for VerifyResources {
    fn drop(&mut self) {
        let held = *self.held.get_mut();
        if held > 0 {
            self.memory
                .sub_bytes(rizzdb_core::MemoryClass::MaintenanceRecovery, held);
        }
    }
}

impl rizzdb_core::ctx::Resources for VerifyResources {
    fn check_cancel(&self) -> Result<()> {
        if self
            .closed
            .as_ref()
            .is_some_and(|c| c.load(rizzdb_sync::sync::Ordering::Acquire))
        {
            return Err(Error::Closed);
        }
        #[cfg(feature = "testing")]
        if self.failpoint.as_ref().is_some_and(|fp| fp.step()) {
            return Err(Error::query_cancelled(
                rizzdb_core::CancelKind::UserRequest,
                "verify cancelled",
            ));
        }
        if let Some(check_cancel) = self.check_cancel.as_deref() {
            check_cancel()?;
        }
        if self
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
        {
            if let Some(check_cancel) = self.check_cancel.as_deref() {
                check_cancel()?;
            }
            return Err(Error::query_cancelled(
                rizzdb_core::CancelKind::UserRequest,
                "verify cancelled",
            ));
        }
        Ok(())
    }

    fn reserve(&self, bytes: usize) -> Result<()> {
        self.check_cancel()?;
        if bytes == 0 {
            return Ok(());
        }
        #[cfg(feature = "testing")]
        let trips_before = self.memory.oom_failpoint_trips();
        if self.try_claim_atomic(bytes) {
            return Ok(());
        }
        #[cfg(feature = "testing")]
        let failpoint_tripped = self.memory.oom_failpoint_trips() > trips_before;
        #[cfg(not(feature = "testing"))]
        let failpoint_tripped = false;
        if !failpoint_tripped
            && self.try_reclaim_and_retry(bytes, &mut || self.try_claim_atomic(bytes))
        {
            return Ok(());
        }
        Err(self
            .memory
            .budget_exceeded_error(rizzdb_core::MemoryClass::MaintenanceRecovery, bytes as u64))
    }

    fn release(&self, bytes: usize) {
        self.release_atomic(bytes);
    }

    fn try_claim_lock_free(&self, bytes: usize) -> bool {
        // Check only atomic flags here: callers require lock-freedom, while `check_cancel`
        // may read a mutex-protected cancellation reason.
        if self
            .closed
            .as_ref()
            .is_some_and(|c| c.load(rizzdb_sync::sync::Ordering::Acquire))
            || self
                .cancel
                .as_ref()
                .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
        {
            return false;
        }
        self.try_claim_atomic(bytes)
    }

    fn release_lock_free(&self, bytes: usize) {
        self.release_atomic(bytes);
    }

    fn try_reclaim_for(&self, bytes: usize) -> bool {
        self.memory
            .try_reclaim_for_class(rizzdb_core::MemoryClass::MaintenanceRecovery, bytes as u64)
    }

    fn try_reclaim_and_retry(&self, bytes: usize, retry: &mut dyn FnMut() -> bool) -> bool {
        self.memory.with_reclaim_retry(
            rizzdb_core::MemoryClass::MaintenanceRecovery,
            bytes as u64,
            retry,
        )
    }

    #[cfg(feature = "testing")]
    fn oom_failpoint_trips(&self) -> u64 {
        self.memory.oom_failpoint_trips()
    }

    fn remaining_bytes(&self) -> Option<usize> {
        let cap = self
            .memory
            .fair_budget(rizzdb_core::MemoryClass::MaintenanceRecovery, 0);
        let used = self
            .memory
            .used(rizzdb_core::MemoryClass::MaintenanceRecovery);
        Some(usize::try_from(cap.saturating_sub(used)).unwrap_or(usize::MAX))
    }

    fn statement(&self) -> rizzdb_core::ctx::SharedResources {
        self.tracked_resources()
    }

    fn tracked_resources(&self) -> rizzdb_core::ctx::SharedResources {
        match self.weak.upgrade() {
            Some(this) => rizzdb_core::ctx::SharedResources::new(
                this as std::sync::Arc<dyn rizzdb_core::ctx::Resources + Send + Sync>,
            ),
            None => rizzdb_core::ctx::SharedResources::default(),
        }
    }

    fn statement_micros(&self) -> i64 {
        0
    }

    fn time_zone(&self) -> &rizzdb_core::TimeZone {
        &rizzdb_core::TimeZone::UTC
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn enum_def(
        &self,
        _id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        None
    }

    fn random_u64(&self) -> u64 {
        rizzdb_core::ctx::default_random_u64()
    }

    fn hash_seed(&self) -> (u64, u64) {
        (0, 0)
    }
}

/// Enters a `MaintenanceRecovery`-budgeted statement context on `txn` for online or offline
/// cross-structure verification (`docs/internals/storage-and-wal.md`).
pub(super) fn enter_verify_statement(
    txn: &crate::Txn<'_>,
    memory: &std::sync::Arc<rizzdb_core::MemoryManager>,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    closed: Option<std::sync::Arc<rizzdb_sync::sync::AtomicBool>>,
) -> crate::StatementGuard {
    enter_verify_statement_inner(
        txn,
        memory,
        cancel,
        None,
        closed,
        #[cfg(feature = "testing")]
        None,
    )
}

fn enter_verify_statement_inner(
    txn: &crate::Txn<'_>,
    memory: &std::sync::Arc<rizzdb_core::MemoryManager>,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    check_cancel: Option<std::sync::Arc<dyn Fn() -> Result<()> + Send + Sync>>,
    closed: Option<std::sync::Arc<rizzdb_sync::sync::AtomicBool>>,
    #[cfg(feature = "testing")] failpoint: Option<
        std::sync::Arc<rizzdb_core::ctx::OnIndexFailpoint>,
    >,
) -> crate::StatementGuard {
    let mem = std::sync::Arc::clone(memory);
    let res = std::sync::Arc::new_cyclic(|weak| VerifyResources {
        memory: mem,
        held: std::sync::atomic::AtomicU64::new(0),
        cancel,
        check_cancel,
        closed,
        #[cfg(feature = "testing")]
        failpoint,
        weak: weak.clone(),
    });
    txn.enter_statement(rizzdb_core::ctx::SharedResources::new(res))
}

impl EngineInner {
    /// Returns a snapshot of background scrubbing metrics.
    pub(crate) fn scrub_metrics(&self) -> ScrubMetrics {
        self.tasks.scrub.metrics()
    }

    /// **Test only:** sets a hook run during online verification after manifest inspection.
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn set_verify_hook(&self, hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>) {
        *self
            .hooks
            .verify_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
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
        self.verify_cancellable(options, None)
    }

    /// Like [`Self::verify`], but checks `cancel` cooperatively between verification phases and
    /// files (`ADR-0110`).
    pub fn verify_cancellable(
        &self,
        options: VerifyOptions,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<VerifyReport> {
        self.verify_cancellable_inner(
            options,
            cancel,
            None,
            None,
            #[cfg(feature = "testing")]
            None,
        )
    }

    /// Like [`Self::verify_cancellable`], taking an owned `Arc<AtomicBool>` so cooperative
    /// cancellation also propagates into read-only snapshot scans and index queries.
    pub fn verify_cancellable_arc(
        &self,
        options: VerifyOptions,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<VerifyReport> {
        let cancel_ref = cancel.as_deref();
        self.verify_cancellable_inner(
            options,
            cancel_ref,
            cancel.clone(),
            None,
            #[cfg(feature = "testing")]
            None,
        )
    }

    /// Like [`Self::verify_cancellable_arc`], calling `check_cancel` cooperatively across every
    /// verification phase, file, block, WAL, and cross-structure snapshot check so callers can
    /// propagate exact [`rizzdb_core::CancelKind`] errors (shutdown, memory pressure, statement
    /// timeout, or user request).
    ///
    /// `cancel_flag`, when supplied, is checked atomically on lock-free allocation paths where
    /// `check_cancel` cannot run.
    pub fn verify_with_cancel(
        &self,
        options: VerifyOptions,
        cancel_flag: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        check_cancel: std::sync::Arc<dyn Fn() -> Result<()> + Send + Sync>,
    ) -> Result<VerifyReport> {
        let cancel_ref = cancel_flag.as_deref();
        self.verify_cancellable_inner(
            options,
            cancel_ref,
            cancel_flag.clone(),
            Some(check_cancel),
            #[cfg(feature = "testing")]
            None,
        )
    }

    /// Runs [`Self::verify`] with a deterministic `OnIndex(k)` cancel failpoint stepped at every
    /// verification checkpoint and snapshot scan cancel check.
    #[cfg(feature = "testing")]
    pub fn verify_with_cancel_on_index(
        &self,
        options: VerifyOptions,
        failpoint: std::sync::Arc<rizzdb_core::ctx::OnIndexFailpoint>,
    ) -> Result<VerifyReport> {
        self.verify_cancellable_inner(options, None, None, None, Some(failpoint))
    }

    fn verify_cancellable_inner(
        &self,
        options: VerifyOptions,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        cancel_arc: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        check_cancel: Option<std::sync::Arc<dyn Fn() -> Result<()> + Send + Sync>>,
        #[cfg(feature = "testing")] failpoint: Option<
            std::sync::Arc<rizzdb_core::ctx::OnIndexFailpoint>,
        >,
    ) -> Result<VerifyReport> {
        let owns_mirror = cancel_arc.is_none() && cancel.is_some();
        let cancel_arc = cancel_arc.or_else(|| {
            cancel.map(|flag| {
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                    flag.load(std::sync::atomic::Ordering::Acquire),
                ))
            })
        });
        let cancel_mirror = if owns_mirror {
            cancel_arc.as_deref()
        } else {
            None
        };
        let ctx = VerifyCtx::online(cancel, cancel_mirror, &self.close)
            .with_check_cancel(check_cancel.as_deref());
        #[cfg(feature = "testing")]
        let ctx = ctx.with_failpoint(failpoint.as_deref());
        let _gate = self.close.enter()?;
        if self.poisoned() {
            return Err(Error::Poisoned);
        }
        ctx.check()?;

        let _blob_gc_hold = self.blobs.acquire_gc_hold();
        let (hold, transient_ids) = {
            let mut cp = lock_manifest(&self.checkpoint.manifest);
            let transient = cp.transient_file_ids();
            let hold = cp.hold();
            (hold, transient)
        };
        let held = hold.manifest();
        // Pin the read-only snapshot BEFORE dropping `hold` and `_blob_gc_hold` so file-level
        // verification and cross-structure verification inspect one consistent snapshot
        // (`docs/internals/storage-and-wal.md`). Use a non-revocable `MaintenancePurpose::Verify` pin (`ADR-0017`) so
        // concurrent GC retention cannot revoke the snapshot mid-verification.
        let ro = options
            .check_cross_structures
            .then(|| self.begin_read_only_maintenance(crate::MaintenancePurpose::Verify));
        let _ro_stmt_guard = ro.as_ref().map(|txn| {
            enter_verify_statement_inner(
                txn,
                &self.lsm_env.memory,
                cancel_arc.clone(),
                check_cancel.clone(),
                Some(self.close.closed_flag()),
                #[cfg(feature = "testing")]
                failpoint.clone(),
            )
        });
        let mut report = VerifyReport {
            manifest_n: held.n,
            ..VerifyReport::default()
        };

        // 1. Re-read and verify the active MANIFEST-<n> on disk.
        verify_manifest_on_vfs(self.vfs.as_ref(), held, &mut report)?;
        #[cfg(feature = "testing")]
        {
            let hook = self
                .hooks
                .verify_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        ctx.check()?;

        // Build catalog lookup for table/index formats (row vs column, bitmap/JSON/FTS metadata).
        let cat_snap = self.catalog_snapshot();

        // Track every known file id and verified blob file sizes for orphan & row-ref checks.
        let mut known_ids: FxSet<FileId> = FxSet::new();
        let mut verified_blobs: FxMap<FileId, VerifiedBlob> = FxMap::new();

        // 2. Verify all manifest-referenced files + committed uncheckpointed `.blb` files.
        // 2a. System file (.sys).
        if let Some(fref) = held.system.file {
            known_ids.insert(fref.id);
            verify_small_file_on_vfs(self.vfs.as_ref(), FileKind::System, fref, &mut report)?;
        }

        // 2b. Table files (.tbl full-state or LSM .run files).
        let check_ctx = || ctx.check();
        for (&tid, comp) in &held.tables {
            ctx.check()?;
            match comp {
                TableComponent::FullState(fs) => {
                    if let Some(fref) = fs.file {
                        known_ids.insert(fref.id);
                        verify_small_file_on_vfs(
                            self.vfs.as_ref(),
                            FileKind::Table,
                            fref,
                            &mut report,
                        )?;
                    }
                }
                TableComponent::Lsm(lsm) => {
                    let row_format = latest_table_def(&cat_snap.catalog, tid)
                        .map(crate::lsm::block_format)
                        .unwrap_or(BlockFormat::Entries);
                    for run in lsm.rows.levels.iter().flatten() {
                        ctx.check()?;
                        known_ids.insert(run.file.id);
                        verify_run_file_on_vfs(
                            self.vfs.as_ref(),
                            tid,
                            Tree::Rows,
                            run,
                            &row_format,
                            &check_ctx,
                            &mut report,
                        )?;
                    }
                    for ix_entry in &lsm.indexes {
                        for run in ix_entry.tree.levels.iter().flatten() {
                            ctx.check()?;
                            known_ids.insert(run.file.id);
                            verify_run_file_on_vfs(
                                self.vfs.as_ref(),
                                tid,
                                Tree::Index(ix_entry.index),
                                run,
                                &BlockFormat::Entries,
                                &check_ctx,
                                &mut report,
                            )?;
                        }
                    }
                }
            }
        }

        // 2c. Legacy persisted derived (.idx).
        for (_, d) in held.persisted_derived() {
            ctx.check()?;
            known_ids.insert(d.file.id);
            verify_small_file_on_vfs(self.vfs.as_ref(), FileKind::Index, d.file, &mut report)?;
        }

        // 2d. Manifest-registered derived index segments (.seg: bitmap, JSON bitmap, FTS).
        for (&idx_id, entry) in &held.index_segments {
            ctx.check()?;
            let idx_def = latest_index_def(&cat_snap.catalog, idx_id).cloned();
            let tdef = idx_def
                .as_ref()
                .and_then(|d| latest_table_def(&cat_snap.catalog, d.table))
                .cloned();
            for seg in entry.segments() {
                ctx.check()?;
                known_ids.insert(seg.file.id);
                verify_index_segment_on_vfs(
                    self.vfs.as_ref(),
                    entry.family,
                    seg,
                    idx_def.as_ref(),
                    tdef.as_ref(),
                    &self.lsm_env.memory,
                    // Isolate verification handles from the live query FilePool so temporary
                    // `.seg` readers never evict hot query descriptors (`docs/internals/storage-and-wal.md`).
                    None,
                    &check_ctx,
                    &mut report,
                )?;
            }
        }

        // 2e. Out-of-row `.blb` files (manifest + committed pending-manifest).
        let mut all_blobs: BTreeMap<FileId, FileRef> =
            held.blobs.iter().map(|(&fid, e)| (fid, e.file)).collect();
        for e in self.blobs.all_entries() {
            all_blobs.entry(e.file.id).or_insert(e.file);
        }
        for (fid, fref) in all_blobs {
            ctx.check()?;
            known_ids.insert(fid);
            verify_blob_file_on_vfs(
                self.vfs.as_ref(),
                fid,
                fref,
                &check_ctx,
                &mut verified_blobs,
                &mut report,
            )?;
        }

        ctx.check()?;
        // 3. Verify WAL segments pinned by `FileHold`, tolerating concurrent live appends on the
        //    active tail segment during online verification (`docs/internals/storage-and-wal.md`). Replay checks start at
        //    `hold.min_replay_from()` (commits at or below it are already durable in the manifest
        //    and their earlier chunk segments may have been cleaned up), while per-segment CRC
        //    checks still cover every segment pinned back to `hold.wal_min_replay_from()`.
        verify_wal_on_vfs(
            self.vfs.as_ref(),
            hold.min_replay_from(),
            hold.wal_min_replay_from(),
            false,
            false,
            ctx,
            &mut report,
        )?;

        ctx.check()?;
        // 4. Orphan file check on disk.
        if options.check_orphans {
            self.verify_no_orphans(&known_ids, &transient_ids, &mut report);
        }

        drop(hold);
        drop(_blob_gc_hold);

        ctx.check()?;
        // 5. Cross-structure invariants in bounded memory on the unified snapshot.
        if let Some(ro) = ro {
            self.verify_cross_structures_with_vfs(
                &ro,
                self.vfs.as_ref(),
                &verified_blobs,
                ctx,
                &mut report,
            )?;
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
    /// `Closed` after close, `Poisoned` if the engine is already poisoned, or
    /// `MemoryBudgetExceeded` / `QueryCancelled` if verification aborts on resource limits.
    pub fn scrub_step(&self) -> Result<ScrubReport> {
        let _gate = self.close.enter()?;
        if self.poisoned() {
            return Err(Error::Poisoned);
        }

        let _blob_gc_hold = self.blobs.acquire_gc_hold();
        let hold = lock_manifest(&self.checkpoint.manifest).hold();
        let max_files = self.config.scrub.max_files_per_step.max(1);
        let all_targets = self.build_scrub_queue(&hold);

        let batch: Vec<ScrubTarget> = {
            let mut cur = self.tasks.scrub.cursor.lock();
            let live_names: FxSet<String> =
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
        let mut step_report = ScrubReport::default();

        let check_close = || self.close.check();
        for target in batch {
            self.close.check()?;
            let mut tmp = VerifyReport::default();
            match &target {
                ScrubTarget::Small(kind, fref) => {
                    verify_small_file_on_vfs(self.vfs.as_ref(), *kind, *fref, &mut tmp)?;
                }
                ScrubTarget::Run {
                    table,
                    tree,
                    run,
                    is_row_tree,
                } => {
                    let format = if *is_row_tree {
                        latest_table_def(&cat_snap.catalog, *table)
                            .map(crate::lsm::block_format)
                            .unwrap_or(BlockFormat::Entries)
                    } else {
                        BlockFormat::Entries
                    };
                    verify_run_file_on_vfs(
                        self.vfs.as_ref(),
                        *table,
                        *tree,
                        run,
                        &format,
                        &check_close,
                        &mut tmp,
                    )?;
                }
                ScrubTarget::IndexSeg { index, family, seg } => {
                    let idx_def = latest_index_def(&cat_snap.catalog, *index).cloned();
                    let tdef = idx_def
                        .as_ref()
                        .and_then(|d| latest_table_def(&cat_snap.catalog, d.table))
                        .cloned();
                    verify_index_segment_on_vfs(
                        self.vfs.as_ref(),
                        *family,
                        seg,
                        idx_def.as_ref(),
                        tdef.as_ref(),
                        &self.lsm_env.memory,
                        // Isolate background scrub handles from the live query FilePool so
                        // temporary `.seg` readers never evict hot query descriptors (`docs/internals/storage-and-wal.md`).
                        None,
                        &check_close,
                        &mut tmp,
                    )?;
                }
                ScrubTarget::Blob(fref) => {
                    let mut ignored = FxMap::new();
                    verify_blob_file_on_vfs(
                        self.vfs.as_ref(),
                        fref.id,
                        *fref,
                        &check_close,
                        &mut ignored,
                        &mut tmp,
                    )?;
                }
                ScrubTarget::WalSegment(name) => {
                    tmp.files_checked += 1;
                    match verify_wal_segment_file_cancellable(
                        self.vfs.as_ref(),
                        name,
                        false,
                        &check_close,
                    ) {
                        Ok(bytes) => tmp.bytes_checked += bytes,
                        Err(e) => match classify_verify_err(e) {
                            VerifyErrorClass::Abort(abort) => return Err(abort),
                            VerifyErrorClass::Io(err) => tmp.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::IoError,
                                target: name.clone(),
                                detail: err.to_string(),
                            }),
                            VerifyErrorClass::Corruption(err) => tmp.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::WalCorrupted,
                                target: name.clone(),
                                detail: err.to_string(),
                            }),
                        },
                    }
                }
            }
            step_report.files_scrubbed += tmp.files_checked;
            step_report.bytes_scrubbed =
                step_report.bytes_scrubbed.saturating_add(tmp.bytes_checked);
            if !tmp.findings.is_empty() {
                for f in &tmp.findings {
                    if f.kind != VerifyFindingKind::IoError {
                        self.send_event(&Event::ScrubCorruption {
                            file: f.target.clone(),
                            detail: f.detail.clone(),
                        });
                    }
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
        let corruption_findings = step_report
            .findings
            .iter()
            .filter(|f| f.kind != VerifyFindingKind::IoError)
            .count() as u64;
        if corruption_findings > 0 {
            self.tasks
                .scrub
                .corruption_count
                .fetch_add(corruption_findings, Ordering::Relaxed);
        }
        if !step_report.findings.is_empty() {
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
            let mut cur = self.tasks.scrub.cursor.lock();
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
            let mut cur = self.tasks.scrub.cursor.lock();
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
        let due = self.tasks.scrub.cursor.lock().next_due;
        if let Some(due) = due
            && self.clock().now() < due
        {
            self.wake_task_at(StorageTask::Scrub, Some(due));
            return Step::Idle;
        }
        match self.scrub_step() {
            Ok(_) => {
                let next_due = self.tasks.scrub.cursor.lock().next_due;
                if let Some(due) = next_due {
                    self.wake_task_at(StorageTask::Scrub, Some(due));
                }
                Step::Idle
            }
            Err(Error::Closed | Error::Poisoned) => Step::Done,
            Err(_) => {
                let due = self
                    .clock()
                    .now()
                    .saturating_add(self.config.scrub.interval);
                self.tasks.scrub.cursor.lock().next_due = Some(due);
                self.wake_task_at(StorageTask::Scrub, Some(due));
                Step::Idle
            }
        }
    }

    fn build_scrub_queue(&self, hold: &FileHold) -> Vec<ScrubTarget> {
        let held = hold.manifest();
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
        let mut seen_blobs: FxSet<FileId> = FxSet::new();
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
        let wal_min = hold.wal_min_replay_from();
        if let Ok(segs) = list_segments(self.vfs.as_ref()) {
            // Scrub only sealed (non-final) WAL segments that remain pinned by `FileHold`
            // (never racing with WAL cleanup of already-covered segments, `docs/internals/storage-and-wal.md`).
            for (i, (_, name)) in segs.iter().enumerate() {
                if i + 1 == segs.len() {
                    break;
                }
                if segs[i + 1].0 <= wal_min.next() {
                    continue;
                }
                q.push(ScrubTarget::WalSegment(name.clone()));
            }
        }
        q
    }

    fn verify_no_orphans(
        &self,
        known_ids: &FxSet<FileId>,
        transient_ids: &FxSet<FileId>,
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
        // during the directory listing are never falsely flagged as orphans (`docs/internals/storage-and-wal.md`, `docs/internals/storage-and-wal.md`).
        let (session_first_id, allocated_next_id, latest_transient, latest_known) = {
            let cp = lock_manifest(&self.checkpoint.manifest);
            let latest_known: FxSet<FileId> = cp.current().files().map(|(_, f)| f.id).collect();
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
}

#[cfg(test)]
mod verify_resources_tests {
    use super::*;
    use rizzdb_core::ctx::Resources;
    use rizzdb_core::{MemoryClass, MemoryManager, MemoryShares, TrackedVec};

    #[test]
    fn verify_resources_lock_free_contract() {
        let shares = MemoryShares::from_budget(64 * 1024).with_maintenance_recovery(4_096);
        let mgr = MemoryManager::with_shares(64 * 1024, shares);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closed = std::sync::Arc::new(rizzdb_sync::sync::AtomicBool::new(false));
        let res = std::sync::Arc::new_cyclic(|weak| VerifyResources {
            memory: std::sync::Arc::clone(&mgr),
            held: std::sync::atomic::AtomicU64::new(0),
            cancel: Some(std::sync::Arc::clone(&cancel)),
            check_cancel: None,
            closed: Some(std::sync::Arc::clone(&closed)),
            #[cfg(feature = "testing")]
            failpoint: None,
            weak: weak.clone(),
        });

        // `statement()` and `tracked_resources()` must return non-default handles backed by self.
        assert!(res.statement().is_some());
        assert!(res.tracked_resources().is_some());
        assert!(res.metered());
        assert_eq!(res.remaining_bytes(), Some(4_096));

        // Direct reserve/release + over-release safety.
        res.reserve(1_024).unwrap();
        assert_eq!(mgr.used(MemoryClass::MaintenanceRecovery), 1_024);
        assert!(matches!(
            res.reserve(4_000),
            Err(Error::MemoryBudgetExceeded { .. })
        ));
        assert_eq!(mgr.used(MemoryClass::MaintenanceRecovery), 1_024);
        res.release(5_000); // saturating against held
        assert_eq!(mgr.used(MemoryClass::MaintenanceRecovery), 0);

        // Lock-free TrackedVec admission and drop refund.
        {
            let mut tv: TrackedVec<u8> = TrackedVec::new_query(res.tracked_resources());
            tv.try_reserve_exact(1_024).unwrap();
            assert!(mgr.used(MemoryClass::MaintenanceRecovery) >= 1_024);
            assert!(tv.try_reserve_exact(8_192).is_err());
        }
        assert_eq!(mgr.used(MemoryClass::MaintenanceRecovery), 0);

        // Cancel & closed flags propagate through check_cancel, statement(), and try_claim_lock_free.
        cancel.store(true, std::sync::atomic::Ordering::Release);
        assert!(matches!(
            res.check_cancel(),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(matches!(
            res.statement().check_cancel(),
            Err(Error::QueryCancelled { .. })
        ));
        assert!(!res.try_claim_lock_free(16));
        cancel.store(false, std::sync::atomic::Ordering::Release);

        // Drop refunds any unreleased bytes cleanly.
        res.reserve(512).unwrap();
        assert_eq!(mgr.used(MemoryClass::MaintenanceRecovery), 512);
        drop(res);
        assert_eq!(mgr.used(MemoryClass::MaintenanceRecovery), 0);
    }

    #[test]
    fn verify_resources_check_cancel_keeps_try_claim_lock_free() {
        use rizzdb_core::CancelKind;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let shares = MemoryShares::from_budget(64 * 1024).with_maintenance_recovery(4_096);
        let mgr = MemoryManager::with_shares(64 * 1024, shares);
        let cancel = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(rizzdb_sync::sync::AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let check_cancel: Arc<dyn Fn() -> Result<()> + Send + Sync> = Arc::new(move || {
            calls_cb.fetch_add(1, Ordering::Relaxed);
            Err(Error::cancelled(CancelKind::StatementTimeout))
        });
        let res = Arc::new_cyclic(|weak| VerifyResources {
            memory: Arc::clone(&mgr),
            held: std::sync::atomic::AtomicU64::new(0),
            cancel: Some(Arc::clone(&cancel)),
            check_cancel: Some(check_cancel),
            closed: Some(Arc::clone(&closed)),
            #[cfg(feature = "testing")]
            failpoint: None,
            weak: weak.clone(),
        });

        assert!(matches!(
            res.check_cancel(),
            Err(Error::QueryCancelled {
                kind: CancelKind::StatementTimeout,
                ..
            })
        ));
        assert!(matches!(
            res.statement().check_cancel(),
            Err(Error::QueryCancelled {
                kind: CancelKind::StatementTimeout,
                ..
            })
        ));
        assert!(matches!(
            res.reserve(64),
            Err(Error::QueryCancelled {
                kind: CancelKind::StatementTimeout,
                ..
            })
        ));
        assert_eq!(mgr.used(MemoryClass::MaintenanceRecovery), 0);

        let calls_before = calls.load(Ordering::Relaxed);
        assert!(
            res.try_claim_lock_free(64),
            "try_claim_lock_free must only inspect atomic flags and succeed when they are clear"
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            calls_before,
            "try_claim_lock_free must never invoke check_cancel"
        );
        assert_eq!(mgr.used(MemoryClass::MaintenanceRecovery), 64);
        res.release_lock_free(64);
        assert_eq!(mgr.used(MemoryClass::MaintenanceRecovery), 0);

        // Even when the atomic flag is also set, `check_cancel()` must preserve its exact kind
        // rather than downgrading to `UserRequest`, while `try_claim_lock_free` stops atomically.
        cancel.store(true, Ordering::Release);
        assert!(matches!(
            res.check_cancel(),
            Err(Error::QueryCancelled {
                kind: CancelKind::StatementTimeout,
                ..
            })
        ));
        assert!(!res.try_claim_lock_free(64));
    }
}
