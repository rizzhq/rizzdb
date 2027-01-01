//! Unified generic segmented derived-index store (`docs/internals/indexes-and-segments.md`, `ADR-0083`, `ADR-0041`).
//!
//! Replaces per-family `.seg` orchestration stores (`Bitmap`, `JsonBitmap`, `Fulltext`) with one
//! family-agnostic [`SegmentedIndexStore<F>`] parameterized by [`SegmentFamily`] and an
//! object-safe [`DerivedIndexStore`] trait used across maintenance, GC, budget eviction,
//! checkpointing, recovery, and clean close.

pub mod build;
pub mod lifecycle;
pub mod recovery;

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use rizzdb_core::{
    ColumnId, IndexDef, IndexId, MemoryClass, MemoryGuard, MemoryManager, MemorySlot, Result, Row,
    RowId, TableDef, TableId, Timestamp, Value,
};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::{SegmentDelta, SegmentReader};
use rizzdb_log::Vfs;
use rizzdb_log::checkpoint::RetireQueue;
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};
use rizzdb_store::authority::{ManifestMutex, lock_manifest};
use rizzdb_store::lsm::{LsmAuthority, LsmEnv};
use rizzdb_store::table::{Projection, ReadCache, TableReader};
use rizzdb_sync::clock::{Clock, MonoTime};
use rizzdb_sync::locks::{
    KeyedRankedEngineMutex, RankedEngineMutex, RankedEngineMutexGuard, RankedRwLock, rank,
};
use rizzdb_sync::sync::EngineCondvar;

pub use self::build::{
    BuildContext, BuildExecutor, SPILL_MERGE_FANIN, TempSegSpill, cleanup_temp_segs,
    collect_clean_run_groups, decode_run_chunk, finish_base_segment_reader, for_each_clean_group,
    run_clean_run_waves, scan_table_columns_bounded, write_single_base_segment,
};
pub use self::lifecycle::{
    CapturedSegmentIndex, FlushedFrozen, ManifestIndexStamp, StagedSegmentCheckpoint,
    manifest_index_stamp,
};
pub use self::recovery::{
    RecoveredSeg, RecoveredSegLive, RecoveredSegMap, Step5bAcc, cleanup_file_ids,
};

/// Default maximum in-memory delta size per segmented index before freezing for flush (4 MiB).
pub const DEFAULT_MAX_DELTA_BYTES: u64 = 4 * 1024 * 1024;
/// Minimum allowed delta cap for bitmap indexes (used under tiny memtable settings / tests).
pub const MIN_MAX_DELTA_BYTES: u64 = 64 * 1024;
/// Minimum allowed delta cap for derived FTS and JSON bitmap indexes.
pub const MIN_DERIVED_DELTA_BYTES: u64 = 32 * 1024;

/// Computes the per-index in-memory delta cap for derived FTS/JSON bitmap indexes from `LsmConfig`.
#[must_use]
pub fn derived_max_delta_bytes(memtable_bytes: u64, memory_budget: u64) -> u64 {
    let by_mem = memtable_bytes / 2;
    let by_budget = memory_budget / 8;
    by_mem
        .min(by_budget)
        .clamp(MIN_DERIVED_DELTA_BYTES, DEFAULT_MAX_DELTA_BYTES)
}

/// Borrowed view of one pending transactional row write passed to [`SegmentFamily::prepare_index_ops`].
#[derive(Clone, Copy, Debug)]
pub enum SegWriteOp<'a> {
    /// Insert of a new row image.
    Insert(&'a Row),
    /// Full replacement of an existing row image.
    Update(&'a Row),
    /// In-place column patch `(new_row, changed_columns)`.
    Patch(&'a Row, &'a [ColumnId]),
    /// Deletion of an existing row.
    Delete,
    /// Cancelled write (no-op).
    Cancelled,
}

/// Result of one non-retry maintenance step on a single derived index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaintainOutcome {
    /// No work was due or index was absent/locked.
    Idle,
    /// At least one GC-unblock, flush, or merge step completed.
    Progressed,
    /// Index is parked in [`BuildState::PendingRetry`] and requires engine-level retry dispatch.
    NeedsRetry,
}

/// Estimates heap bytes held by one projected pre-image entry `(RowId, Vec<Value>)` in a `BTreeMap`.
pub(crate) fn projected_row_bytes(vals: &[Value]) -> u64 {
    let payload: usize = vals
        .iter()
        .map(rizzdb_core::query_memory::value_bytes)
        .sum();
    // RowId key + BTreeMap node overhead + Vec header.
    payload.saturating_add(48) as u64
}

/// Bridges `rizzdb_lsm::BlockCache` and the shared `rizzdb_log::FilePool` (`ADR-0106`) to
/// `rizzdb_index::segment::cache::SegmentCache` without introducing a crate edge between
/// `rizzdb-index` and `rizzdb-lsm`.
#[derive(Debug)]
pub struct BlockCacheAdapter {
    cache: Arc<rizzdb_lsm::BlockCache>,
    file_pool: Arc<rizzdb_log::FilePool>,
    memory: Arc<MemoryManager>,
}

impl BlockCacheAdapter {
    /// Creates a new [`SegmentCache`] adapter backed by `cache`, `file_pool`, and `memory`.
    pub fn new(
        cache: Arc<rizzdb_lsm::BlockCache>,
        file_pool: Arc<rizzdb_log::FilePool>,
        memory: Arc<MemoryManager>,
    ) -> Self {
        Self {
            cache,
            file_pool,
            memory,
        }
    }
}

impl SegmentCache for BlockCacheAdapter {
    fn get_any(&self, file: FileId, offset: u64, part: u32) -> Option<Arc<dyn Any + Send + Sync>> {
        self.cache.get_custom_any(file, offset, part)
    }

    fn insert_any(
        &self,
        file: FileId,
        offset: u64,
        part: u32,
        value: Arc<dyn Any + Send + Sync>,
        charge: u64,
    ) {
        self.cache
            .insert_custom_any(file, offset, part, value, charge);
    }

    fn evict_file(&self, file: FileId, keys: &[(u64, u32)]) {
        self.cache.evict_file(file, keys.iter().copied());
    }

    fn evict_all_of_file(&self, file: FileId) {
        self.cache.evict_all_of_file(file);
    }

    fn file_pool(&self) -> Option<Arc<rizzdb_log::FilePool>> {
        Some(Arc::clone(&self.file_pool))
    }

    fn memory(&self) -> Arc<MemoryManager> {
        Arc::clone(&self.memory)
    }
}

/// Cache-bypassing [`SegmentCache`] governed by `memory` and optional shared [`rizzdb_log::FilePool`]
/// so spilled base builds and verification respect `LsmConfig::max_open_runs` without polluting
/// `BlockCache` (`ADR-0106`, `ADR-0113`).
pub fn uncached_segment_cache(
    memory: Arc<MemoryManager>,
    file_pool: Option<Arc<rizzdb_log::FilePool>>,
) -> Arc<dyn SegmentCache> {
    match file_pool {
        Some(pool) => {
            Arc::new(rizzdb_index::segment::cache::NoopSegmentCache::with_file_pool(memory, pool))
        }
        None => Arc::new(rizzdb_index::segment::cache::NoopSegmentCache::new(memory)),
    }
}

/// Allocates one manifest-leased `FileId` for a new `.seg` file.
pub fn alloc_segment_file_id(manifest: &ManifestMutex) -> Result<FileId> {
    let mut c = lock_manifest(manifest);
    c.allocate()
}

/// Bundled inputs to [`SegmentFamily::make_snapshot`].
pub struct SnapshotParts<'a, F: SegmentFamily + ?Sized> {
    /// Index definition.
    pub def: &'a IndexDef,
    /// Family-specific parsed specification.
    pub spec: &'a F::Spec,
    /// Optional base segment reader.
    pub base: Option<Arc<F::Reader>>,
    /// Chronologically ordered delta segment readers.
    pub deltas: Vec<Arc<F::Reader>>,
    /// Chronologically ordered frozen in-memory deltas awaiting flush.
    pub frozen: Vec<Arc<F::Delta>>,
    /// Active in-memory delta receiving new commits.
    pub active: F::Delta,
    /// Minimum MVCC snapshot timestamp covered by this snapshot.
    pub lower: Timestamp,
    /// Highest commit timestamp reflected by this snapshot.
    pub upper: Timestamp,
}

/// Bundled inputs to [`SegmentFamily::open_reader`].
pub struct OpenSegParams<'a, F: SegmentFamily + ?Sized> {
    /// Backing VFS.
    pub vfs: &'a dyn Vfs,
    /// Index definition.
    pub def: &'a IndexDef,
    /// Family-specific specification.
    pub spec: &'a F::Spec,
    /// Manifest segment reference to validate against.
    pub seg_ref: &'a IndexSegmentRef,
    /// Segment block cache and memory manager.
    pub cache: Arc<dyn SegmentCache>,
}

/// Bundled inputs to [`SegmentFamily::flush_delta`].
pub struct FlushSegParams<'a, F: SegmentFamily + ?Sized> {
    /// Backing VFS.
    pub vfs: &'a dyn Vfs,
    /// Allocated target `.seg` file ID.
    pub file_id: FileId,
    /// Index definition.
    pub def: &'a IndexDef,
    /// Family-specific specification.
    pub spec: &'a F::Spec,
    /// In-memory delta to flush.
    pub delta: &'a F::Delta,
    /// Whether to write as a base segment (`is_base = true`).
    pub as_base: bool,
    /// Previous lower coverage timestamp.
    pub prev_lower: Timestamp,
    /// Current MVCC GC version horizon.
    pub version_horizon: Timestamp,
}

/// Bundled inputs to [`SegmentFamily::merge_segments`].
pub struct MergeSegParams<'a, F: SegmentFamily + ?Sized> {
    /// Backing VFS.
    pub vfs: &'a dyn Vfs,
    /// Allocated output `.seg` file ID.
    pub file_id: FileId,
    /// Index definition.
    pub def: &'a IndexDef,
    /// Family-specific specification.
    pub spec: &'a F::Spec,
    /// Optional input base segment (only when `as_base = true`).
    pub base: Option<&'a F::Reader>,
    /// Chronologically ordered input delta segments.
    pub deltas: &'a [Arc<F::Reader>],
    /// Whether to produce a base segment (`is_base = true`).
    pub as_base: bool,
    /// Current MVCC GC version horizon.
    pub version_horizon: Timestamp,
}

/// Family-specific codec, delta algebra, and base-segment build hooks for
/// [`SegmentedIndexStore`] (`docs/internals/indexes-and-segments.md`).
pub trait SegmentFamily: Send + Sync + 'static {
    /// Manifest family discriminator.
    const FAMILY: IndexSegmentFamily;
    /// Probe name fired when a manifest install fails after writing a `.seg` file.
    const INSTALL_ERR_PROBE: &'static str;

    /// Parsed family-specific index specification.
    type Spec: Clone + Send + Sync + 'static;
    /// Mutable in-memory delta accumulating row changes.
    type Delta: SegmentDelta<RowChange = Self::RowChange>;
    /// Immutable on-disk `.seg` reader.
    type Reader: SegmentReader;
    /// Immutable MVCC snapshot published for concurrent readers.
    type Snapshot: Send + Sync + 'static;
    /// Single-row signed change prepared outside `CommitSection`.
    type RowChange: Clone + Send + Sync + 'static;
    /// Auxiliary metrics metadata produced by [`Self::prepare_index_ops`].
    type ChangeMeta: Clone + Default + Send + Sync + 'static;
    /// Auxiliary metrics metadata produced for prebuilt bulk-load deltas.
    type PrebuiltMeta: Clone + Default + Send + Sync + 'static;
    /// Per-index atomic metrics container.
    type Metrics: Default + Send + Sync + 'static;

    /// Returns a fresh empty delta for `spec`.
    fn empty_delta(spec: &Self::Spec) -> Self::Delta;

    /// Creates a new per-index metrics container.
    fn new_metrics(_spec: &Self::Spec) -> Self::Metrics {
        Self::Metrics::default()
    }

    /// Records batch metrics inside `CommitSection` before applying `changes`.
    fn record_batch_metrics(
        _metrics: &Self::Metrics,
        _spec: &Self::Spec,
        _changes: &[Self::RowChange],
        _meta: &Self::ChangeMeta,
    ) {
    }

    /// Records metrics for a prebuilt delta applied inside `CommitSection`.
    fn record_prebuilt_metrics(_metrics: &Self::Metrics, _meta: &Self::PrebuiltMeta) {}

    /// Constructs an immutable reader snapshot from `parts`.
    fn make_snapshot(parts: SnapshotParts<'_, Self>) -> Self::Snapshot;

    /// Opens and validates an on-disk `.seg` file.
    fn open_reader(params: OpenSegParams<'_, Self>) -> Result<Self::Reader>;

    /// Flushes an in-memory delta to a new `.seg` file.
    fn flush_delta(params: FlushSegParams<'_, Self>) -> Result<IndexSegmentRef>;

    /// Merges an optional base and delta `.seg` files into one new `.seg` file.
    fn merge_segments(params: MergeSegParams<'_, Self>) -> Result<(IndexSegmentRef, Timestamp)>;

    /// Merges temporary disjoint/intermediate base-build spill segments (defaults to
    /// [`Self::merge_segments`]; families with disjoint/nosync temp-merge fast paths override it).
    fn merge_temp_segments(
        params: MergeSegParams<'_, Self>,
    ) -> Result<(IndexSegmentRef, Timestamp)> {
        Self::merge_segments(params)
    }

    /// Extracts family spec from `IndexDef` + `TableDef` if `def.kind` matches this family.
    fn spec_from_def(def: &IndexDef, table_def: &TableDef) -> Option<Self::Spec>;

    /// Columns of `table` read by this index (for pre-image projection; callers deduplicate and
    /// sort across indexes).
    fn indexed_columns(def: &IndexDef, spec: &Self::Spec) -> Vec<ColumnId>;

    /// Prepares row changes for one index from shared projected pre-images.
    fn prepare_index_ops(
        def: &IndexDef,
        spec: &Self::Spec,
        table_def: &TableDef,
        ops: &[(RowId, SegWriteOp<'_>)],
        proj_cols: &[ColumnId],
        old_by_row: &BTreeMap<RowId, Vec<Value>>,
    ) -> (Vec<Self::RowChange>, Self::ChangeMeta);

    /// Whether `prepare_index_ops` output should be recorded in `PreparedSegCommit::by_index`.
    fn has_prepared_work(changes: &[Self::RowChange], _meta: &Self::ChangeMeta) -> bool {
        !changes.is_empty()
    }

    /// Merges auxiliary metadata `more` into `dst` when coalescing sub-batches for the same index.
    fn merge_change_meta(_dst: &mut Self::ChangeMeta, _more: Self::ChangeMeta) {}

    /// Builds a base `.seg` file at `at_ts` with bounded memory, tiered spill compaction, and
    /// chunk-boundary close checks (`docs/internals/indexes-and-segments.md`).
    #[allow(clippy::too_many_arguments)]
    fn build_base_segment(
        def: &IndexDef,
        spec: &Self::Spec,
        table_def: &TableDef,
        reader: &dyn TableReader,
        lsm_storage: Option<&LsmAuthority>,
        executor: Option<&dyn BuildExecutor>,
        at_ts: Timestamp,
        ctx: &BuildContext<'_>,
    ) -> Result<Option<Arc<Self::Reader>>>;

    /// Extracts a row change during WAL replay from optional old/new projected values
    /// (indexed by `proj_cols`).
    fn extract_recovery_change(
        def: &IndexDef,
        spec: &Self::Spec,
        row_id: RowId,
        proj_cols: &[ColumnId],
        old_vals: Option<&[Value]>,
        new_vals: Option<&[Value]>,
    ) -> Option<Self::RowChange>;

    /// Family-specific delta-cap floor (e.g., `64 KiB`).
    fn min_delta_bytes() -> u64 {
        MIN_MAX_DELTA_BYTES
    }

    /// Whether `index_stats.builds` should be incremented when a post-commit build completes.
    fn count_build_stat() -> bool {
        false
    }
}

/// Prepared signed changes for one transaction across all live indexes of family `F`, computed
/// outside `CommitSection`.
#[derive(Clone, Debug)]
pub struct PreparedSegCommit<F: SegmentFamily> {
    /// Indexes inspected during preparation (to detect concurrent `CREATE INDEX` races).
    pub prepared_indexes: BTreeSet<IndexId>,
    /// Per-index row changes prepared outside `CommitSection`.
    pub by_index: Vec<(IndexId, Vec<F::RowChange>, F::ChangeMeta)>,
    /// Prebuilt deltas (e.g. from bulk load) ready to install inside `CommitSection`.
    pub prebuilt_deltas: Vec<(IndexId, F::Delta, F::PrebuiltMeta)>,
}

impl<F: SegmentFamily> Default for PreparedSegCommit<F> {
    fn default() -> Self {
        Self {
            prepared_indexes: BTreeSet::new(),
            by_index: Vec::new(),
            prebuilt_deltas: Vec::new(),
        }
    }
}

impl<F: SegmentFamily> PreparedSegCommit<F> {
    /// Returns `true` when there are no per-index changes or prebuilt deltas to apply.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_index.is_empty() && self.prebuilt_deltas.is_empty()
    }
}

/// Post-commit base-build lifecycle state for a segmented derived index (`docs/internals/indexes-and-segments.md`).
pub enum BuildState<F: SegmentFamily> {
    /// Initial base segment is installed; reads are served from `published`.
    Live,
    /// Initial base scan at `scan_ts` is actively running outside `CommitSection`.
    /// Concurrent commits `> scan_ts` buffer in `active`/`frozen`; when `frozen` grows,
    /// `spill_frozen_during_scan` flushes frozen deltas into `staged_deltas` temp `.seg` files so
    /// RAM stays bounded.
    ActiveScan {
        /// Snapshot timestamp being scanned.
        scan_ts: Timestamp,
        /// Temporary `.seg` files flushed from concurrent `> scan_ts` deltas during the scan.
        staged_deltas: Vec<(IndexSegmentRef, Arc<F::Reader>)>,
    },
    /// Previous build attempt failed transiently (e.g. `ENOSPC`). No `SnapshotPin` or buffered
    /// deltas are retained during backoff; background maintenance retries from a fresh snapshot
    /// once `next_retry` elapses.
    PendingRetry {
        /// Earliest monotonic timestamp for the next background retry attempt.
        next_retry: Option<MonoTime>,
        /// Number of consecutive failed build attempts.
        attempts: u32,
    },
}

impl<F: SegmentFamily> BuildState<F> {
    /// Returns `true` if the index is live and serving reads.
    #[inline]
    #[must_use]
    pub fn is_live(&self) -> bool {
        matches!(self, Self::Live)
    }

    /// Returns `true` if the index is currently running an initial base scan.
    #[inline]
    #[must_use]
    pub fn is_active_scan(&self) -> bool {
        matches!(self, Self::ActiveScan { .. })
    }

    /// Returns `true` if the index is parked awaiting a retryable base build.
    #[inline]
    #[must_use]
    pub fn is_pending_retry(&self) -> bool {
        matches!(self, Self::PendingRetry { .. })
    }
}

/// Mutable state of one live segmented index under its leaf mutex (never held across VFS I/O).
pub struct SegmentIndexState<F: SegmentFamily> {
    /// Base segment reader, if one has been written.
    pub base: Option<Arc<F::Reader>>,
    /// Chronologically ordered delta segment readers.
    pub deltas: Vec<Arc<F::Reader>>,
    /// Chronologically ordered frozen in-memory deltas awaiting flush.
    pub frozen: Vec<Arc<F::Delta>>,
    /// Active mutable in-memory delta receiving new commits.
    pub active: F::Delta,
    /// Highest timestamp durably covered by `base + deltas` in the manifest.
    pub replay_from: Timestamp,
    /// Minimum MVCC snapshot timestamp covered by this index.
    pub lower: Timestamp,
    /// Last commit timestamp applied to this index (or creation timestamp).
    pub upper: Timestamp,
    /// Current build lifecycle state.
    pub build_state: BuildState<F>,
    /// When `Some(rf)`, a stale `manifest.index_segments` entry at `replay_from = rf` still exists
    /// on disk while this index is parked in `PendingRetry` or undergoing an `ActiveScan` retry.
    /// Caps LSM GC horizon at `rf` until `finish_building` replaces the manifest entry or the
    /// index is dropped (`ADR-0083`, `docs/internals/indexes-and-segments.md`).
    pub stale_manifest_replay_from: Option<Timestamp>,
    /// `true` after `DROP INDEX` / `DROP TABLE` (set inside `CommitSection` before any manifest
    /// `Remove` edit so concurrent flushes/builds can never resurrect a dropped index).
    pub dropped: bool,
    /// Resident delta bytes (`active + frozen`) last accounted into the store's `MemorySlot`.
    pub accounted_bytes: u64,
}

impl<F: SegmentFamily> SegmentIndexState<F> {
    /// Returns the total resident delta bytes across `active` and `frozen`.
    #[must_use]
    pub fn current_delta_bytes(&self) -> u64 {
        let frozen_b: u64 = self.frozen.iter().map(|f| f.approx_bytes()).sum();
        self.active.approx_bytes().saturating_add(frozen_b)
    }

    /// Materializes a reader snapshot from this state.
    pub fn snapshot(&self, def: &IndexDef, spec: &F::Spec) -> F::Snapshot {
        F::make_snapshot(SnapshotParts {
            def,
            spec,
            base: self.base.clone(),
            deltas: self.deltas.clone(),
            frozen: self.frozen.clone(),
            active: self.active.clone(),
            lower: self.lower,
            upper: self.upper,
        })
    }

    /// Returns `true` while the index is not in [`BuildState::Live`].
    #[must_use]
    pub fn is_building(&self) -> bool {
        !self.build_state.is_live()
    }
}

/// Live handle for one segmented derived index (`docs/internals/indexes-and-segments.md`).
pub struct LiveSegmentIndex<F: SegmentFamily> {
    /// Index catalog definition.
    pub def: IndexDef,
    /// Family-specific specification.
    pub spec: F::Spec,
    /// Shared published snapshot for concurrent readers (`None` while building or dropped).
    published: RankedRwLock<Option<Arc<F::Snapshot>>, { rank::SEG_PUBLISHED }>,
    /// Serializes background flush, merge, checkpoint, and build install for this index.
    /// Lock order: `io_lock` (ascending `IndexId`, `rank::SEG_IO`) -> `manifest` -> `state`.
    /// Never takes `COMMIT`.
    io_lock: KeyedRankedEngineMutex<(), { rank::SEG_IO }>,
    /// Leaf state mutex (in-memory only, never held across VFS I/O or manifest locks).
    pub state: Arc<RankedEngineMutex<SegmentIndexState<F>, { rank::SEG_STATE }>>,
    /// Notified when `build_state` transitions to `Live` or `dropped` to `true`.
    pub ready_cv: Arc<EngineCondvar>,
    /// Family-specific atomic counters (e.g., bitmap `dirty_inserts` / `unchanged_skips`).
    pub metrics: F::Metrics,
}

impl<F: SegmentFamily> LiveSegmentIndex<F> {
    /// Creates a new live segment index handle from its definition, spec, and initial state.
    pub fn new(def: IndexDef, spec: F::Spec, state: SegmentIndexState<F>) -> Self {
        let initial_pub = if state.is_building() || state.dropped {
            None
        } else {
            Some(Arc::new(state.snapshot(&def, &spec)))
        };
        let metrics = F::new_metrics(&spec);
        let key = u64::from(def.id.get());
        Self {
            def,
            spec,
            published: RankedRwLock::new(initial_pub),
            io_lock: KeyedRankedEngineMutex::new(key, ()),
            state: Arc::new(RankedEngineMutex::new(state)),
            ready_cv: Arc::new(EngineCondvar::new()),
            metrics,
        }
    }

    /// Acquires this index's I/O serialization mutex (enforces ascending `IndexId` order via
    /// `rank::SEG_IO` when locking multiple indexes, and never taken while holding `CommitSection`).
    pub fn lock_io(&self) -> RankedEngineMutexGuard<'_, (), { rank::SEG_IO }> {
        self.io_lock.lock()
    }

    /// Non-blocking `io_lock` acquisition for background maintenance.
    pub fn try_lock_io(&self) -> Option<RankedEngineMutexGuard<'_, (), { rank::SEG_IO }>> {
        self.io_lock.try_lock()
    }

    /// O(1) concurrent load of the latest published snapshot.
    #[inline]
    pub fn load_snapshot(&self) -> Option<Arc<F::Snapshot>> {
        self.published.read().clone()
    }

    /// Alias for [`Self::load_snapshot`] used by FTS query callers.
    #[inline]
    pub fn snapshot(&self) -> Option<Arc<F::Snapshot>> {
        self.load_snapshot()
    }

    /// Registers a clock-advance wake hook for `self.ready_cv` (`ADR-0017`).
    ///
    /// Acquires `self.state` before `notify_all` so a clock advance concurrent with the waiter's
    /// predicate check cannot lose its wakeup (safe from deadlock because `before_wait` always
    /// runs with `self.state` unlocked).
    fn register_clock_wake(&self, clock: &dyn Clock) -> Arc<dyn Fn() + Send + Sync> {
        let state = Arc::clone(&self.state);
        let cv = Arc::clone(&self.ready_cv);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _guard = state.lock();
            cv.notify_all();
        });
        clock.on_advance(Arc::downgrade(&wake));
        wake
    }

    /// Whether this index has been marked dropped in-place (awaiting post-commit removal).
    #[must_use]
    pub fn is_dropped(&self) -> bool {
        self.state.lock().dropped
    }

    /// Waits for initial build to complete (returns `None` if dropped, closed, or parked in
    /// `PendingRetry`), routing wait slices through `clock.before_wait` and `clock.on_advance`.
    pub fn wait_ready(
        &self,
        clock: &dyn Clock,
        closed: &dyn Fn() -> bool,
    ) -> Option<Arc<F::Snapshot>> {
        if let Some(snap) = self.load_snapshot() {
            return Some(snap);
        }
        let _wake = self.register_clock_wake(clock);
        loop {
            {
                let st = self.state.lock();
                if !st.build_state.is_active_scan() || st.dropped || closed() {
                    break;
                }
            }
            let slice = clock.before_wait(Duration::from_millis(5));
            if slice.is_zero() {
                // Zero-sleep simulated clock (e.g. halted `SimHaltClock` or single-threaded
                // `SimAutoClock`): yield once rather than hot-spinning or saturating `MonoTime`.
                #[cfg(all(shuttle, not(loom)))]
                shuttle::thread::yield_now();
                #[cfg(not(all(shuttle, not(loom))))]
                std::thread::yield_now();
                break;
            }
            let st = self.state.lock();
            if !st.build_state.is_active_scan() || st.dropped || closed() {
                break;
            }
            let (guard, _) = st.wait_timeout(&self.ready_cv, slice);
            drop(guard);
        }
        self.load_snapshot()
    }

    /// Parks on `ready_cv` until initial build completes, `timeout` elapses on `clock`, or
    /// `closed()` becomes true. Wakes immediately on `ready_cv.notify_all()` or clock advance.
    pub fn wait_ready_timeout(
        &self,
        timeout: Duration,
        clock: &dyn Clock,
        closed: &dyn Fn() -> bool,
    ) -> Option<Arc<F::Snapshot>> {
        if let Some(snap) = self.load_snapshot() {
            return Some(snap);
        }
        let _wake = self.register_clock_wake(clock);
        let deadline = clock.now().saturating_add(timeout);
        loop {
            if let Some(snap) = self.load_snapshot() {
                return Some(snap);
            }
            let now = {
                let st = self.state.lock();
                if !st.build_state.is_active_scan() || st.dropped || closed() {
                    break;
                }
                let now = clock.now();
                if now >= deadline {
                    break;
                }
                now
            };
            let step = deadline.saturating_since(now).min(Duration::from_millis(5));
            let slice = clock.before_wait(step);
            if slice.is_zero() {
                if clock.now() <= now {
                    // Guard against a clock that returns zero without advancing simulated time.
                    break;
                }
                continue;
            }
            let st = self.state.lock();
            if !st.build_state.is_active_scan() || st.dropped || closed() {
                break;
            }
            if clock.now() >= deadline {
                break;
            }
            let (guard, _) = st.wait_timeout(&self.ready_cv, slice);
            drop(guard);
        }
        self.load_snapshot()
    }

    /// Returns `(lower, upper, replay_from, delta_count, frozen_count, delta_bytes, building, dropped)`.
    pub fn status(
        &self,
    ) -> (
        Timestamp,
        Timestamp,
        Timestamp,
        usize,
        usize,
        u64,
        bool,
        bool,
    ) {
        let st = self.state.lock();
        (
            st.lower,
            st.upper,
            st.replay_from,
            st.deltas.len(),
            st.frozen.len(),
            st.current_delta_bytes(),
            st.is_building(),
            st.dropped,
        )
    }

    /// Publishes a fresh snapshot from `st`, returning any old snapshot to drop outside locks.
    pub fn publish_locked(&self, st: &SegmentIndexState<F>) -> Option<Arc<F::Snapshot>> {
        let next = if st.is_building() || st.dropped {
            None
        } else {
            Some(Arc::new(st.snapshot(&self.def, &self.spec)))
        };
        std::mem::replace(&mut *self.published.write(), next)
    }
}

struct SegmentRegistry<F: SegmentFamily> {
    by_id: BTreeMap<IndexId, Arc<LiveSegmentIndex<F>>>,
    by_table: BTreeMap<TableId, Vec<IndexId>>,
}

impl<F: SegmentFamily> Default for SegmentRegistry<F> {
    fn default() -> Self {
        Self {
            by_id: BTreeMap::new(),
            by_table: BTreeMap::new(),
        }
    }
}

/// Engine-wide registry and lifecycle coordinator for one segmented derived-index family
/// (`docs/internals/indexes-and-segments.md`).
pub struct SegmentedIndexStore<F: SegmentFamily> {
    registry: RankedRwLock<SegmentRegistry<F>, { rank::SEG_REGISTRY }>,
    cache: Arc<dyn SegmentCache>,
    max_delta_bytes: u64,
    total_delta_bytes: AtomicU64,
    /// Leaf mutex synchronizing `total_delta_bytes` updates to `memory_slot`.
    bytes_mu: RankedEngineMutex<u64, { rank::LEAF }>,
    memory_slot: MemorySlot,
    /// Weak handles to live segment readers for deferred retirement (`ADR-0036`).
    open_readers: RankedEngineMutex<BTreeMap<FileId, Weak<F::Reader>>, { rank::LEAF }>,
}

impl<F: SegmentFamily> SegmentedIndexStore<F> {
    /// Creates an empty store backed by `cache`, capped at `max_delta_bytes`, and accounted into `memory_slot`.
    pub fn new(
        cache: Arc<dyn SegmentCache>,
        max_delta_bytes: u64,
        memory_slot: MemorySlot,
    ) -> Self {
        let max_delta_bytes = max_delta_bytes.max(F::min_delta_bytes());
        Self {
            registry: RankedRwLock::new(SegmentRegistry::default()),
            cache,
            max_delta_bytes,
            total_delta_bytes: AtomicU64::new(0),
            bytes_mu: RankedEngineMutex::new(0),
            memory_slot,
            open_readers: RankedEngineMutex::new(BTreeMap::new()),
        }
    }

    /// Returns a cloned handle to the backing [`SegmentCache`].
    pub fn cache(&self) -> Arc<dyn SegmentCache> {
        Arc::clone(&self.cache)
    }

    /// Returns the effective per-index active delta cap in bytes.
    #[must_use]
    pub fn max_delta_bytes(&self) -> u64 {
        self.max_delta_bytes
    }

    /// Records a weak reference to `reader` so retirement can defer deletion until readers drop.
    pub fn track_reader(&self, reader: &Arc<F::Reader>) {
        let mut map = self.open_readers.lock();
        map.insert(reader.file_id(), Arc::downgrade(reader));
    }

    /// Attaches deferred retirement (`ADR-0036`) to any live readers owned by this store among
    /// `unreferenced`, returning the remaining entries for immediate retirement.
    pub fn defer_retire_owned(
        &self,
        queue: &RetireQueue,
        unreferenced: impl IntoIterator<Item = (FileId, FileKind)>,
    ) -> Vec<(FileId, FileKind)> {
        let mut leftover = Vec::new();
        let mut map = self.open_readers.lock();
        for (fid, kind) in unreferenced {
            if kind == FileKind::IndexSegment
                && let Some(weak) = map.remove(&fid)
                && let Some(reader) = weak.upgrade()
            {
                reader.defer_retire(queue.clone());
                continue;
            }
            leftover.push((fid, kind));
        }
        leftover
    }

    /// Retires `unreferenced` files, deferring any still held by open segment readers.
    pub fn retire_unreferenced(
        &self,
        queue: &RetireQueue,
        unreferenced: impl IntoIterator<Item = (FileId, FileKind)>,
    ) {
        let leftover = self.defer_retire_owned(queue, unreferenced);
        if !leftover.is_empty() {
            queue.retire_all(leftover);
        }
    }

    /// Total resident in-memory delta bytes across all indexes in this store.
    #[inline]
    #[must_use]
    pub fn memory_bytes(&self) -> u64 {
        self.total_delta_bytes.load(Ordering::Relaxed)
    }

    /// Total resident segment metadata bytes across all live readers in this store.
    #[must_use]
    pub fn segment_metadata_bytes(&self) -> u64 {
        let mut total = 0u64;
        for live in self.all_indexes() {
            let st = live.state.lock();
            if let Some(b) = &st.base {
                total = total.saturating_add(b.metadata_bytes());
            }
            for d in &st.deltas {
                total = total.saturating_add(d.metadata_bytes());
            }
        }
        total
    }

    /// Adjusts the store's accounted delta byte counter and [`MemorySlot`].
    pub fn adjust_bytes(&self, before: u64, after: u64) {
        if before == after {
            return;
        }
        let mut total = self.bytes_mu.lock();
        *total = if after > before {
            total.saturating_add(after - before)
        } else {
            total.saturating_sub(before - after)
        };
        let now = *total;
        self.total_delta_bytes.store(now, Ordering::Relaxed);
        self.memory_slot.set(now);
    }

    /// Returns `(IndexId, TableId, delta_bytes)` of the index with the largest resident delta.
    pub fn largest_delta_index(&self, skip_locked_io: bool) -> Option<(IndexId, TableId, u64)> {
        let indexes = self.all_indexes();
        let mut best: Option<(IndexId, TableId, u64)> = None;
        for live in indexes {
            if skip_locked_io && live.try_lock_io().is_none() {
                continue;
            }
            let st = live.state.lock();
            if st.dropped || st.is_building() {
                continue;
            }
            let bytes = st.current_delta_bytes();
            if bytes > 0 && best.is_none_or(|(_, _, b)| bytes > b) {
                best = Some((live.def.id, live.def.table, bytes));
            }
        }
        best
    }

    /// Freezes `index`'s non-empty active delta for budget eviction when no frozen delta is pending.
    pub fn freeze_active_for_budget(&self, index: IndexId) -> bool {
        let Some(live) = self.get(index) else {
            return false;
        };
        let old = {
            let mut st = live.state.lock();
            if st.dropped || st.is_building() || !st.frozen.is_empty() || st.active.is_empty() {
                return false;
            }
            let frozen = std::mem::replace(&mut st.active, F::empty_delta(&live.spec));
            st.frozen.push(Arc::new(frozen));
            live.publish_locked(&st)
        };
        drop(old);
        true
    }

    /// Looks up a live index handle by [`IndexId`].
    pub fn get(&self, index: IndexId) -> Option<Arc<LiveSegmentIndex<F>>> {
        self.registry.read().by_id.get(&index).cloned()
    }

    /// Returns all live index handles belonging to `table`.
    pub fn indexes_of_table(&self, table: TableId) -> Vec<Arc<LiveSegmentIndex<F>>> {
        let reg = self.registry.read();
        let Some(ids) = reg.by_table.get(&table) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| reg.by_id.get(id).cloned())
            .collect()
    }

    /// Alias for [`Self::indexes_of_table`].
    pub fn indexes_of(&self, table: TableId) -> Vec<Arc<LiveSegmentIndex<F>>> {
        self.indexes_of_table(table)
    }

    /// Returns `true` if `table` has at least one registered index in this store.
    #[must_use]
    pub fn has_table_indexes(&self, table: TableId) -> bool {
        self.registry
            .read()
            .by_table
            .get(&table)
            .is_some_and(|v| !v.is_empty())
    }

    /// Returns `true` if any non-dropped index on `written` tables was created after `prepared`
    /// was built.
    #[must_use]
    pub fn has_unprepared_indexes(
        &self,
        written: &BTreeSet<TableId>,
        prepared: &PreparedSegCommit<F>,
    ) -> bool {
        let reg = self.registry.read();
        for table in written {
            if let Some(ids) = reg.by_table.get(table) {
                for id in ids {
                    if !prepared.prepared_indexes.contains(id)
                        && reg.by_id.get(id).is_some_and(|live| !live.is_dropped())
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Raises the cached `replay_from` watermark of `index` after an external manifest update.
    pub fn note_replay_from_raised(&self, index: IndexId, replay_from: Timestamp) {
        if let Some(live) = self.get(index) {
            let mut st = live.state.lock();
            if !st.dropped {
                st.replay_from = st.replay_from.max(replay_from);
            }
        }
    }

    /// Returns all live index handles registered in this store.
    pub fn all_indexes(&self) -> Vec<Arc<LiveSegmentIndex<F>>> {
        self.registry.read().by_id.values().cloned().collect()
    }

    /// Registers a fully live index (used during recovery or tests).
    #[allow(clippy::too_many_arguments)]
    pub fn register_live(
        &self,
        def: IndexDef,
        spec: F::Spec,
        base: Option<Arc<F::Reader>>,
        deltas: Vec<Arc<F::Reader>>,
        active: F::Delta,
        replay_from: Timestamp,
        lower: Timestamp,
        upper: Timestamp,
    ) -> Arc<LiveSegmentIndex<F>> {
        if let Some(b) = &base {
            self.track_reader(b);
        }
        for d in &deltas {
            self.track_reader(d);
        }
        let bytes = active.approx_bytes();
        let st = SegmentIndexState {
            base,
            deltas,
            frozen: Vec::new(),
            active,
            replay_from,
            lower: lower.min(upper),
            upper,
            build_state: BuildState::Live,
            stale_manifest_replay_from: None,
            dropped: false,
            accounted_bytes: bytes,
        };
        self.insert_registry(def, spec, st, bytes)
    }

    /// Registers an index in `ActiveScan` mode (called inside `CommitSection` so concurrent
    /// commits `> at_ts` buffer in `active`/`frozen` while the base `.seg` is built outside
    /// `CommitSection`).
    pub fn register_building(
        &self,
        def: IndexDef,
        spec: F::Spec,
        at_ts: Timestamp,
    ) -> Arc<LiveSegmentIndex<F>> {
        let active = F::empty_delta(&spec);
        let st = SegmentIndexState {
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active,
            replay_from: at_ts,
            lower: at_ts,
            upper: at_ts,
            build_state: BuildState::ActiveScan {
                scan_ts: at_ts,
                staged_deltas: Vec::new(),
            },
            stale_manifest_replay_from: None,
            dropped: false,
            accounted_bytes: 0,
        };
        self.insert_registry(def, spec, st, 0)
    }

    /// Registers an index in `PendingRetry` mode (e.g., after reopen hit `ENOSPC` during base
    /// rebuild): reads return `NotCovered`, no deltas are buffered in RAM, and background
    /// maintenance retries building from a fresh snapshot.
    pub fn register_pending_retry(
        &self,
        def: IndexDef,
        spec: F::Spec,
        at_ts: Timestamp,
    ) -> Arc<LiveSegmentIndex<F>> {
        self.register_pending_retry_with_manifest(def, spec, at_ts, None)
    }

    /// Like [`Self::register_pending_retry`], additionally recording `stale_manifest_replay_from`
    /// when an older `manifest.index_segments` entry remains on disk so LSM GC never compacts row
    /// pre-images below it before the retry build replaces that entry (`ADR-0083`, `docs/internals/indexes-and-segments.md`).
    pub fn register_pending_retry_with_manifest(
        &self,
        def: IndexDef,
        spec: F::Spec,
        at_ts: Timestamp,
        stale_manifest_replay_from: Option<Timestamp>,
    ) -> Arc<LiveSegmentIndex<F>> {
        let active = F::empty_delta(&spec);
        let st = SegmentIndexState {
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active,
            replay_from: at_ts,
            lower: at_ts,
            upper: at_ts,
            build_state: BuildState::PendingRetry {
                next_retry: None,
                attempts: 0,
            },
            stale_manifest_replay_from,
            dropped: false,
            accounted_bytes: 0,
        };
        self.insert_registry(def, spec, st, 0)
    }

    fn insert_registry(
        &self,
        def: IndexDef,
        spec: F::Spec,
        st: SegmentIndexState<F>,
        bytes: u64,
    ) -> Arc<LiveSegmentIndex<F>> {
        let live = Arc::new(LiveSegmentIndex::new(def.clone(), spec, st));
        let mut reg = self.registry.write();
        if let Some(old) = reg.by_id.insert(def.id, Arc::clone(&live)) {
            let old_st = old.state.lock();
            self.adjust_bytes(old_st.accounted_bytes, 0);
        }
        let entry = reg.by_table.entry(def.table).or_default();
        if !entry.contains(&def.id) {
            entry.push(def.id);
        }
        self.adjust_bytes(0, bytes);
        live
    }

    /// Marks `index` as dropped in-place (safe to call inside `CommitSection` before any manifest
    /// `Remove` edit so concurrent flushes/builds cannot resurrect a dropped index, `docs/internals/indexes-and-segments.md`).
    pub fn mark_dropped(&self, index: IndexId) {
        let Some(live) = self.get(index) else {
            return;
        };
        let old = {
            let mut st = live.state.lock();
            if st.dropped {
                return;
            }
            st.dropped = true;
            st.stale_manifest_replay_from = None;
            let old = live.publish_locked(&st);
            live.ready_cv.notify_all();
            old
        };
        drop(old);
    }

    /// Completes an `ActiveScan` build, installing `base` plus any `staged_deltas` written during
    /// the scan while preserving concurrent commits buffered in `active`/`frozen`.
    pub fn finish_building(
        &self,
        live: &LiveSegmentIndex<F>,
        base: Option<Arc<F::Reader>>,
        staged_deltas: Vec<Arc<F::Reader>>,
        replay_from: Timestamp,
    ) {
        if let Some(b) = &base {
            self.track_reader(b);
        }
        for d in &staged_deltas {
            self.track_reader(d);
        }
        let old = {
            let mut st = live.state.lock();
            if st.dropped {
                return;
            }
            st.base = base;
            if !staged_deltas.is_empty() {
                st.deltas.extend(staged_deltas);
                st.deltas.sort_by_key(|d| d.min_ts());
            }
            st.replay_from = st.replay_from.max(replay_from);
            st.upper = st.upper.max(replay_from);
            st.lower = st.lower.min(st.upper);
            st.build_state = BuildState::Live;
            st.stale_manifest_replay_from = None;
            let old = live.publish_locked(&st);
            live.ready_cv.notify_all();
            old
        };
        drop(old);
    }

    /// Transitions an `ActiveScan` index to `PendingRetry` after a transient build/install error,
    /// clearing any buffered deltas and staged temp `.seg` files so RAM stays 0 during backoff.
    pub fn park_pending_retry(
        &self,
        live: &LiveSegmentIndex<F>,
        vfs: &dyn Vfs,
        next_retry: Option<MonoTime>,
    ) {
        let (staged, old_snap) = {
            let mut st = live.state.lock();
            if st.dropped {
                return;
            }
            let prev_attempts = match &st.build_state {
                BuildState::PendingRetry { attempts, .. } => *attempts,
                _ => 0,
            };
            let prev_state = std::mem::replace(
                &mut st.build_state,
                BuildState::PendingRetry {
                    next_retry,
                    attempts: prev_attempts.saturating_add(1),
                },
            );
            let staged = match prev_state {
                BuildState::ActiveScan { staged_deltas, .. } => staged_deltas,
                _ => Vec::new(),
            };
            st.frozen.clear();
            st.active = F::empty_delta(&live.spec);
            let prev_b = st.accounted_bytes;
            st.accounted_bytes = 0;
            self.adjust_bytes(prev_b, 0);
            let old = live.publish_locked(&st);
            live.ready_cv.notify_all();
            (staged, old)
        };
        drop(old_snap);
        let mut staged = staged;
        cleanup_temp_segs::<F>(vfs, &mut staged);
    }

    /// Removes `index` from the registry, marks it dropped, releases memory accounting, and
    /// cleans up any staged building temp `.seg` files if `vfs` is provided.
    pub fn remove_with_vfs(
        &self,
        index: IndexId,
        vfs: Option<&dyn Vfs>,
    ) -> Option<Arc<LiveSegmentIndex<F>>> {
        let removed = {
            let mut reg = self.registry.write();
            let live = reg.by_id.remove(&index)?;
            if let Some(ids) = reg.by_table.get_mut(&live.def.table) {
                ids.retain(|id| *id != index);
                if ids.is_empty() {
                    reg.by_table.remove(&live.def.table);
                }
            }
            live
        };
        let (staged, old) = {
            let mut st = removed.state.lock();
            st.dropped = true;
            st.stale_manifest_replay_from = None;
            let prev_state = std::mem::replace(&mut st.build_state, BuildState::Live);
            let staged = match prev_state {
                BuildState::ActiveScan { staged_deltas, .. } => staged_deltas,
                _ => Vec::new(),
            };
            let prev_b = st.accounted_bytes;
            st.base = None;
            st.deltas.clear();
            st.frozen.clear();
            st.active = F::empty_delta(&removed.spec);
            st.accounted_bytes = 0;
            self.adjust_bytes(prev_b, 0);
            let old = removed.publish_locked(&st);
            removed.ready_cv.notify_all();
            (staged, old)
        };
        drop(old);
        if let Some(vfs) = vfs {
            let mut staged = staged;
            cleanup_temp_segs::<F>(vfs, &mut staged);
        } else {
            drop(staged);
        }
        Some(removed)
    }

    /// Prepares signed changes outside `CommitSection` for every touched table with live indexes.
    ///
    /// Meters pre-image maps in `MemoryClass::TxnSpill` via `self.cache.memory()` (`ADR-0113`).
    pub fn prepare_for_writes<'a, FDef, FReader>(
        &self,
        writes: impl IntoIterator<Item = (TableId, RowId, SegWriteOp<'a>)>,
        read_ts: Timestamp,
        table_def: FDef,
        table_reader: FReader,
    ) -> Result<PreparedSegCommit<F>>
    where
        FDef: Fn(TableId) -> Result<Arc<TableDef>>,
        FReader: Fn(TableId) -> Result<Arc<dyn TableReader>>,
    {
        self.prepare_for_writes_excluding(
            writes,
            read_ts,
            &BTreeSet::new(),
            table_def,
            table_reader,
        )
    }

    /// Like [`Self::prepare_for_writes`], skipping any index in `skip_indexes` (e.g., indexes
    /// newly registered at this commit's timestamp whose initial backfill will scan `commit_ts`)
    /// and any index already marked dropped in-place, while recording them in `prepared_indexes` so
    /// `has_unprepared_indexes` does not spuriously retry.
    pub fn prepare_for_writes_excluding<'a, FDef, FReader>(
        &self,
        writes: impl IntoIterator<Item = (TableId, RowId, SegWriteOp<'a>)>,
        read_ts: Timestamp,
        skip_indexes: &BTreeSet<IndexId>,
        table_def: FDef,
        table_reader: FReader,
    ) -> Result<PreparedSegCommit<F>>
    where
        FDef: Fn(TableId) -> Result<Arc<TableDef>>,
        FReader: Fn(TableId) -> Result<Arc<dyn TableReader>>,
    {
        let mut by_table: BTreeMap<TableId, Vec<(RowId, SegWriteOp<'a>)>> = BTreeMap::new();
        for (t, id, op) in writes {
            if matches!(op, SegWriteOp::Cancelled) {
                continue;
            }
            by_table.entry(t).or_default().push((id, op));
        }
        if by_table.is_empty() {
            let mut prepared = PreparedSegCommit::default();
            prepared
                .prepared_indexes
                .extend(skip_indexes.iter().copied());
            return Ok(prepared);
        }

        let mut prepared = PreparedSegCommit::default();
        let mem = self.cache.memory();
        for (table_id, ops) in by_table {
            let mut indexes = self.indexes_of_table(table_id);
            indexes.retain(|live| {
                if skip_indexes.contains(&live.def.id) || live.is_dropped() {
                    prepared.prepared_indexes.insert(live.def.id);
                    false
                } else {
                    true
                }
            });
            if indexes.is_empty() {
                continue;
            }
            let def = table_def(table_id)?;
            let mut col_set: BTreeSet<ColumnId> = BTreeSet::new();
            for live in &indexes {
                for c in F::indexed_columns(&live.def, &live.spec) {
                    col_set.insert(c);
                }
            }
            let proj_cols: Vec<ColumnId> = col_set.into_iter().collect();

            let reader = if ops
                .iter()
                .any(|&(_, op)| !matches!(op, SegWriteOp::Insert(_) | SegWriteOp::Cancelled))
            {
                Some(table_reader(table_id)?)
            } else {
                None
            };

            const SUB_BATCH: usize = 256;
            let mut old_guard = MemoryGuard::empty(Arc::clone(&mem), MemoryClass::TxnSpill);
            let mut old_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
            let mut need_old_ids: Vec<RowId> = Vec::with_capacity(SUB_BATCH);

            for sub_ops in ops.chunks(SUB_BATCH) {
                need_old_ids.clear();
                for &(id, op) in sub_ops {
                    match op {
                        SegWriteOp::Insert(_) | SegWriteOp::Cancelled => {}
                        SegWriteOp::Update(_) | SegWriteOp::Delete => need_old_ids.push(id),
                        SegWriteOp::Patch(_, changed) => {
                            if changed.iter().any(|c| proj_cols.binary_search(c).is_ok()) {
                                need_old_ids.push(id);
                            }
                        }
                    }
                }
                old_by_row.clear();
                old_guard.clear();

                if !need_old_ids.is_empty()
                    && let Some(reader) = reader.as_ref()
                {
                    need_old_ids.sort_unstable();
                    need_old_ids.dedup();
                    let batch = reader
                        .multi_get(
                            read_ts,
                            &need_old_ids,
                            Projection::Columns {
                                def: &def,
                                columns: &proj_cols,
                            },
                            ReadCache::Fill,
                            None,
                        )?
                        .into_batch()
                        .expect("a projected read");
                    let mut chunk_bytes = 0u64;
                    let mut rows_out = Vec::with_capacity(batch.row_ids.len());
                    for (j, &rid) in batch.row_ids.iter().enumerate() {
                        let vals: Vec<Value> = batch.columns.iter().map(|col| col.get(j)).collect();
                        chunk_bytes = chunk_bytes.saturating_add(projected_row_bytes(&vals));
                        rows_out.push((rid, vals));
                    }
                    // mem-mandatory: post-WAL chunked publish derived pre-image sub-batch cannot fail without poisoning
                    old_guard.grow_mandatory(chunk_bytes);
                    for (rid, vals) in rows_out {
                        old_by_row.insert(rid, vals);
                    }
                }

                self.prepare_table_with_preimages(
                    &indexes,
                    sub_ops,
                    &def,
                    &proj_cols,
                    &old_by_row,
                    &mut prepared,
                );
            }
            drop(old_by_row);
            drop(old_guard);
        }
        Ok(prepared)
    }

    /// Prepares deltas for one table using pre-fetched projected pre-images shared across all
    /// derived index families during `Txn::prepare()`.
    pub fn prepare_table_with_preimages(
        &self,
        indexes: &[Arc<LiveSegmentIndex<F>>],
        ops: &[(RowId, SegWriteOp<'_>)],
        def: &TableDef,
        proj_cols: &[ColumnId],
        old_by_row: &BTreeMap<RowId, Vec<Value>>,
        prepared: &mut PreparedSegCommit<F>,
    ) {
        for live in indexes {
            prepared.prepared_indexes.insert(live.def.id);
            let (changes, meta) =
                F::prepare_index_ops(&live.def, &live.spec, def, ops, proj_cols, old_by_row);
            if F::has_prepared_work(&changes, &meta) {
                if let Some((_, existing_changes, existing_meta)) = prepared
                    .by_index
                    .iter_mut()
                    .find(|(id, _, _)| *id == live.def.id)
                {
                    existing_changes.extend(changes);
                    F::merge_change_meta(existing_meta, meta);
                } else {
                    prepared.by_index.push((live.def.id, changes, meta));
                }
            }
        }
    }

    /// Applies a prepared commit inside `CommitSection` (in-memory only, O(touched rows)).
    /// Auto-freezes `active` into `frozen` when `approx_bytes >= max_delta_bytes` (including
    /// during `ActiveScan` so `spill_frozen_during_scan` bounds RAM). Skips buffering when in
    /// `PendingRetry` (`docs/internals/indexes-and-segments.md`).
    pub fn apply_prepared(
        &self,
        commit_ts: Timestamp,
        prepared: PreparedSegCommit<F>,
    ) -> (Vec<Arc<F::Snapshot>>, bool) {
        if prepared.is_empty() {
            return (Vec::new(), false);
        }
        let reg = self.registry.read();
        let mut retired = Vec::with_capacity(prepared.by_index.len());
        let mut needs_maint = false;

        for (idx_id, changes, meta) in prepared.by_index {
            let Some(live) = reg.by_id.get(&idx_id) else {
                continue;
            };
            F::record_batch_metrics(&live.metrics, &live.spec, &changes, &meta);
            if changes.is_empty() {
                continue;
            }
            let mut st = live.state.lock();
            if st.dropped || st.build_state.is_pending_retry() {
                continue;
            }
            st.active.apply_row_changes(commit_ts, &changes);
            st.upper = st.upper.max(commit_ts);
            if st.active.approx_bytes() >= self.max_delta_bytes {
                let frozen = std::mem::replace(&mut st.active, F::empty_delta(&live.spec));
                st.frozen.push(Arc::new(frozen));
                if st.build_state.is_live() {
                    needs_maint = true;
                }
            }
            let new_bytes = st.current_delta_bytes();
            let old_bytes = st.accounted_bytes;
            st.accounted_bytes = new_bytes;
            self.adjust_bytes(old_bytes, new_bytes);
            if let Some(old_snap) = live.publish_locked(&st) {
                retired.push(old_snap);
            }
        }

        for (idx_id, delta, meta) in prepared.prebuilt_deltas {
            let Some(live) = reg.by_id.get(&idx_id) else {
                continue;
            };
            F::record_prebuilt_metrics(&live.metrics, &meta);
            if delta.is_empty() {
                continue;
            }
            let mut st = live.state.lock();
            if st.dropped || st.build_state.is_pending_retry() {
                continue;
            }
            if !st.active.is_empty() {
                let prev = std::mem::replace(&mut st.active, F::empty_delta(&live.spec));
                st.frozen.push(Arc::new(prev));
                if st.build_state.is_live() {
                    needs_maint = true;
                }
            }
            if delta.approx_bytes() >= self.max_delta_bytes {
                st.frozen.push(Arc::new(delta));
                if st.build_state.is_live() {
                    needs_maint = true;
                }
            } else {
                st.active = delta;
            }
            st.upper = st.upper.max(commit_ts);
            let new_bytes = st.current_delta_bytes();
            let old_bytes = st.accounted_bytes;
            st.accounted_bytes = new_bytes;
            self.adjust_bytes(old_bytes, new_bytes);
            if let Some(old_snap) = live.publish_locked(&st) {
                retired.push(old_snap);
            }
        }

        (retired, needs_maint)
    }

    /// Caps a table's LSM GC horizon so row versions needed to replay WAL above a derived index's
    /// durable `replay_from` are never compacted away (`ADR-0083`).
    pub fn cap_gc_horizon(&self, table: TableId, horizon: Timestamp) -> (Timestamp, bool) {
        let indexes = self.indexes_of_table(table);
        if indexes.is_empty() {
            return (horizon, false);
        }
        let mut capped = horizon;
        let mut needs_flush = false;
        for live in indexes {
            let st = live.state.lock();
            if st.dropped {
                continue;
            }
            if st.is_building() {
                // A `PendingRetry` or retrying `ActiveScan` index that still has an older
                // `manifest.index_segments` entry on disk must keep pre-images above that stale
                // watermark so a crash before rebuild completes never replays compacted runs
                // (`ADR-0083`, `docs/internals/indexes-and-segments.md`). Do not set `needs_flush` since a building index cannot
                // flush deltas; background retry clears `stale_manifest_replay_from` on install.
                if let Some(rf) = st.stale_manifest_replay_from
                    && rf < capped
                {
                    capped = rf;
                }
                continue;
            }
            if st.replay_from < capped {
                capped = st.replay_from;
            }
            if horizon > st.replay_from {
                needs_flush = true;
            }
        }
        (capped, needs_flush)
    }

    /// Advances `lower` (clamped to `<= upper` so `SnapshotInterval` is never inverted) and
    /// prunes settled `dirty_by_ts` entries `<= version_horizon` from active in-memory deltas.
    pub fn prune_horizon(&self, version_horizon: Timestamp) {
        for live in self.all_indexes() {
            let old = {
                let mut st = live.state.lock();
                if st.dropped || st.is_building() {
                    continue;
                }
                let mut changed = false;
                let target_lower = version_horizon.min(st.upper);
                if target_lower > st.lower {
                    st.lower = target_lower;
                    changed = true;
                }
                if st.active.prune_horizon(version_horizon) {
                    changed = true;
                }
                if changed {
                    let new_bytes = st.current_delta_bytes();
                    let old_bytes = st.accounted_bytes;
                    st.accounted_bytes = new_bytes;
                    self.adjust_bytes(old_bytes, new_bytes);
                    live.publish_locked(&st)
                } else {
                    None
                }
            };
            drop(old);
        }
    }

    /// Registers all segmented indexes recovered by `recovery::open`.
    pub fn install_recovered(&self, recovered: Vec<RecoveredSegLive<F>>) {
        for r in recovered {
            if r.pending_retry {
                self.register_pending_retry_with_manifest(
                    r.def,
                    r.spec,
                    r.replay_from,
                    r.stale_manifest_replay_from,
                );
            } else {
                self.register_live(
                    r.def,
                    r.spec,
                    r.base,
                    r.deltas,
                    r.active,
                    r.replay_from,
                    r.lower,
                    r.upper,
                );
            }
        }
    }
}

/// Object-safe facade over [`SegmentedIndexStore<F>`] (`docs/internals/indexes-and-segments.md`) so engine-level loops
/// drive all derived `.seg` families uniformly.
pub trait DerivedIndexStore: Send + Sync {
    /// Total resident in-memory delta bytes across all indexes in this store.
    fn memory_bytes(&self) -> u64;
    /// Total resident segment metadata bytes across all live readers.
    fn segment_metadata_bytes(&self) -> u64;
    /// Returns `true` if `id` is currently registered in this store.
    fn contains(&self, id: IndexId) -> bool;
    /// Returns all currently registered index IDs.
    fn all_index_ids(&self) -> Vec<IndexId>;
    /// Returns `(IndexId, TableId, delta_bytes)` of the index with the largest resident delta.
    fn largest_delta_index(&self, skip_locked_io: bool) -> Option<(IndexId, TableId, u64)>;
    /// Freezes `id`'s active delta for memory-budget eviction.
    fn freeze_active_for_budget(&self, id: IndexId) -> bool;
    /// Caps a table's GC horizon against all live indexes in this store.
    fn cap_gc_horizon(&self, table: TableId, horizon: Timestamp) -> (Timestamp, bool);
    /// Advances `lower` and prunes settled `dirty_by_ts` entries up to `version_horizon`.
    fn prune_horizon(&self, version_horizon: Timestamp);
    /// Attaches deferred retirement (`ADR-0036`) to open readers owned by this store.
    fn defer_retire_owned(
        &self,
        queue: &RetireQueue,
        unreferenced: Vec<(FileId, FileKind)>,
    ) -> Vec<(FileId, FileKind)>;
    /// Marks `id` as dropped inside `CommitSection`.
    fn mark_dropped(&self, id: IndexId);
    /// Removes `id` from the registry and cleans up any staged build files on `vfs`.
    fn remove_index(&self, id: IndexId, vfs: Option<&dyn Vfs>);
    /// Raises the cached `replay_from` watermark of `id`.
    fn note_replay_from_raised(&self, id: IndexId, replay_from: Timestamp);
    /// Runs maintenance for `id` if live, or returns [`MaintainOutcome::NeedsRetry`] if parked.
    fn maintain_live_by_id(
        &self,
        id: IndexId,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<MaintainOutcome>;
    /// Runs maintenance across all live indexes, returning `(did_work, pending_retry_ids)`.
    fn maintain_live_all(
        &self,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<(bool, Vec<IndexId>)>;
    /// Clean-shutdown flush of all non-empty deltas at `close_ts`.
    fn flush_all_for_close(
        &self,
        close_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        version_horizon: Timestamp,
    ) -> Result<()>;
}

impl<F: SegmentFamily> DerivedIndexStore for SegmentedIndexStore<F> {
    fn memory_bytes(&self) -> u64 {
        SegmentedIndexStore::memory_bytes(self)
    }

    fn segment_metadata_bytes(&self) -> u64 {
        SegmentedIndexStore::segment_metadata_bytes(self)
    }

    fn contains(&self, id: IndexId) -> bool {
        self.get(id).is_some()
    }

    fn all_index_ids(&self) -> Vec<IndexId> {
        self.registry.read().by_id.keys().copied().collect()
    }

    fn largest_delta_index(&self, skip_locked_io: bool) -> Option<(IndexId, TableId, u64)> {
        SegmentedIndexStore::largest_delta_index(self, skip_locked_io)
    }

    fn freeze_active_for_budget(&self, id: IndexId) -> bool {
        SegmentedIndexStore::freeze_active_for_budget(self, id)
    }

    fn cap_gc_horizon(&self, table: TableId, horizon: Timestamp) -> (Timestamp, bool) {
        SegmentedIndexStore::cap_gc_horizon(self, table, horizon)
    }

    fn prune_horizon(&self, version_horizon: Timestamp) {
        SegmentedIndexStore::prune_horizon(self, version_horizon);
    }

    fn defer_retire_owned(
        &self,
        queue: &RetireQueue,
        unreferenced: Vec<(FileId, FileKind)>,
    ) -> Vec<(FileId, FileKind)> {
        SegmentedIndexStore::defer_retire_owned(self, queue, unreferenced)
    }

    fn mark_dropped(&self, id: IndexId) {
        SegmentedIndexStore::mark_dropped(self, id);
    }

    fn remove_index(&self, id: IndexId, vfs: Option<&dyn Vfs>) {
        let _ = self.remove_with_vfs(id, vfs);
    }

    fn note_replay_from_raised(&self, id: IndexId, replay_from: Timestamp) {
        SegmentedIndexStore::note_replay_from_raised(self, id, replay_from);
    }

    fn maintain_live_by_id(
        &self,
        id: IndexId,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<MaintainOutcome> {
        let Some(live) = self.get(id) else {
            return Ok(MaintainOutcome::Idle);
        };
        if live.state.lock().build_state.is_pending_retry() {
            return Ok(MaintainOutcome::NeedsRetry);
        }
        if self.maintain_one(&live, vfs, manifest, lsm_env, version_horizon)? {
            Ok(MaintainOutcome::Progressed)
        } else {
            Ok(MaintainOutcome::Idle)
        }
    }

    fn maintain_live_all(
        &self,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<(bool, Vec<IndexId>)> {
        let mut did_work = false;
        let mut pending = Vec::new();
        for live in self.all_indexes() {
            if live.state.lock().build_state.is_pending_retry() {
                pending.push(live.def.id);
                continue;
            }
            if self.maintain_one(&live, vfs, manifest, lsm_env, version_horizon)? {
                did_work = true;
            }
        }
        Ok((did_work, pending))
    }

    fn flush_all_for_close(
        &self,
        close_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &ManifestMutex,
        version_horizon: Timestamp,
    ) -> Result<()> {
        SegmentedIndexStore::flush_all_for_close(self, close_ts, vfs, manifest, version_horizon)
    }
}

/// Removes an uncommitted temp `.seg` file on disk (best-effort cleanup).
pub fn remove_seg_file(vfs: &dyn Vfs, file_id: FileId) {
    let _ = vfs.remove(&file_name(file_id, FileKind::IndexSegment));
}
