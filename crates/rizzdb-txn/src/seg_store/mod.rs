//! Unified generic segmented derived-index store (`ADR-0107`, `ADR-0083`).
//!
//! Replaces the 3× copy-pasted `.seg` orchestration stores (`Bitmap`, `JsonBitmap`, `Fulltext`)
//! with one family-agnostic [`SegmentedIndexStore<F>`] parameterized by [`SegmentFamily`] and an
//! object-safe [`DerivedIndexStore`] trait used across maintenance, GC, budget eviction,
//! checkpointing, and `Engine::close`.

pub(crate) mod build;
pub(crate) mod lifecycle;
pub(crate) mod query;
pub(crate) mod recovery;
#[cfg(all(test, shuttle))]
mod shuttle_tests;

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use rizzdb_core::{
    ColumnId, IndexDef, IndexId, Result, RowId, TableDef, TableId, Timestamp, Value,
};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::{SegmentDelta, SegmentReader};
use rizzdb_log::Vfs;
use rizzdb_log::checkpoint::{Checkpointer, RetireQueue};
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};
use rizzdb_sync::sync::{
    EngineCondvar, EngineMutex, EngineMutexGuard, RwLock, engine_lock, read, write,
};

use crate::authority::lock_manifest;
use crate::clock::MonoTime;
use crate::table::{LsmStorage, Projection, TableReader};
use crate::txn::WriteOp;
use crate::{EngineInner, Executor};

pub(crate) use self::build::{
    BuildContext, TempSegSpill, cleanup_temp_segs, collect_clean_run_groups, decode_run_chunk,
    finish_base_segment_reader, for_each_clean_group, run_clean_run_waves,
    scan_table_columns_bounded, write_single_base_segment,
};
pub(crate) use self::lifecycle::{CapturedSegmentIndex, StagedSegmentCheckpoint};
pub(crate) use self::recovery::{RecoveredSegLive, RecoveredSegMap};

/// Default maximum in-memory delta size per segmented index before freezing for flush (4 MiB).
pub(crate) const DEFAULT_MAX_DELTA_BYTES: u64 = 4 * 1024 * 1024;
/// Minimum allowed delta cap for bitmap indexes (used under tiny memtable settings / tests).
pub(crate) const MIN_MAX_DELTA_BYTES: u64 = 64 * 1024;
/// Minimum allowed delta cap for derived FTS and JSON bitmap indexes.
pub(crate) const MIN_DERIVED_DELTA_BYTES: u64 = 32 * 1024;

/// Computes the per-index in-memory delta cap for derived FTS/JSON bitmap indexes from `LsmConfig`.
pub(crate) fn derived_max_delta_bytes(memtable_bytes: u64, memory_budget: u64) -> u64 {
    let by_mem = memtable_bytes / 2;
    let by_budget = memory_budget / 8;
    by_mem
        .min(by_budget)
        .clamp(MIN_DERIVED_DELTA_BYTES, DEFAULT_MAX_DELTA_BYTES)
}

/// Bridges `rizzdb_lsm::BlockCache` and the shared `rizzdb_log::FilePool` (`ADR-0106`) to
/// `rizzdb_index::segment::cache::SegmentCache` without introducing a crate edge between
/// `rizzdb-index` and `rizzdb-lsm`.
#[derive(Debug)]
pub(crate) struct BlockCacheAdapter {
    cache: Arc<rizzdb_lsm::BlockCache>,
    file_pool: Arc<rizzdb_log::FilePool>,
    memory: Arc<rizzdb_core::MemoryManager>,
}

impl BlockCacheAdapter {
    pub(crate) fn new(
        cache: Arc<rizzdb_lsm::BlockCache>,
        file_pool: Arc<rizzdb_log::FilePool>,
        memory: Arc<rizzdb_core::MemoryManager>,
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

    fn memory(&self) -> Arc<rizzdb_core::MemoryManager> {
        Arc::clone(&self.memory)
    }
}

/// Cache-bypassing [`SegmentCache`] governed by `memory` and optional shared [`FilePool`] so
/// spilled base builds and verification respect `LsmConfig::max_open_runs` without polluting
/// `BlockCache` (`ADR-0106`, `ADR-0113`).
pub(crate) fn uncached_segment_cache(
    memory: Arc<rizzdb_core::MemoryManager>,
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
pub(crate) fn alloc_segment_file_id(manifest: &EngineMutex<Checkpointer>) -> Result<FileId> {
    let (mut c, _rank) = lock_manifest(manifest);
    c.allocate()
}

/// Bundled inputs to [`SegmentFamily::make_snapshot`].
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(crate) struct SnapshotParts<'a, F: SegmentFamily + ?Sized> {
    pub(crate) def: &'a IndexDef,
    pub(crate) spec: &'a F::Spec,
    pub(crate) base: Option<Arc<F::Reader>>,
    pub(crate) deltas: Vec<Arc<F::Reader>>,
    pub(crate) frozen: Vec<Arc<F::Delta>>,
    pub(crate) active: F::Delta,
    pub(crate) lower: Timestamp,
    pub(crate) upper: Timestamp,
}

/// Bundled inputs to [`SegmentFamily::open_reader`].
pub(crate) struct OpenSegParams<'a, F: SegmentFamily + ?Sized> {
    pub(crate) vfs: &'a dyn Vfs,
    pub(crate) def: &'a IndexDef,
    pub(crate) spec: &'a F::Spec,
    pub(crate) seg_ref: &'a IndexSegmentRef,
    pub(crate) cache: Arc<dyn SegmentCache>,
}

/// Bundled inputs to [`SegmentFamily::flush_delta`].
pub(crate) struct FlushSegParams<'a, F: SegmentFamily + ?Sized> {
    pub(crate) vfs: &'a dyn Vfs,
    pub(crate) file_id: FileId,
    pub(crate) def: &'a IndexDef,
    pub(crate) spec: &'a F::Spec,
    pub(crate) delta: &'a F::Delta,
    pub(crate) as_base: bool,
    pub(crate) prev_lower: Timestamp,
    pub(crate) version_horizon: Timestamp,
}

/// Bundled inputs to [`SegmentFamily::merge_segments`].
pub(crate) struct MergeSegParams<'a, F: SegmentFamily + ?Sized> {
    pub(crate) vfs: &'a dyn Vfs,
    pub(crate) file_id: FileId,
    pub(crate) def: &'a IndexDef,
    pub(crate) spec: &'a F::Spec,
    pub(crate) base: Option<&'a F::Reader>,
    pub(crate) deltas: &'a [Arc<F::Reader>],
    pub(crate) as_base: bool,
    pub(crate) version_horizon: Timestamp,
}

/// Family-specific codec, delta algebra, and base-segment build hooks for
/// [`SegmentedIndexStore`] (`ADR-0107`).
pub(crate) trait SegmentFamily: Send + Sync + 'static {
    const FAMILY: IndexSegmentFamily;
    const INSTALL_ERR_PROBE: &'static str;

    type Spec: Clone + Send + Sync + 'static;
    type Delta: SegmentDelta<RowChange = Self::RowChange>;
    type Reader: SegmentReader;
    type Snapshot: Send + Sync + 'static;
    type RowChange: Clone + Send + Sync + 'static;
    type ChangeMeta: Clone + Default + Send + Sync + 'static;
    type PrebuiltMeta: Clone + Default + Send + Sync + 'static;
    type Metrics: Default + Send + Sync + 'static;

    fn empty_delta(spec: &Self::Spec) -> Self::Delta;

    fn new_metrics(_spec: &Self::Spec) -> Self::Metrics {
        Self::Metrics::default()
    }
    fn record_batch_metrics(
        _metrics: &Self::Metrics,
        _spec: &Self::Spec,
        _changes: &[Self::RowChange],
        _meta: &Self::ChangeMeta,
    ) {
    }
    fn record_prebuilt_metrics(_metrics: &Self::Metrics, _meta: &Self::PrebuiltMeta) {}

    fn make_snapshot(parts: SnapshotParts<'_, Self>) -> Self::Snapshot;

    fn open_reader(params: OpenSegParams<'_, Self>) -> Result<Self::Reader>;

    fn flush_delta(params: FlushSegParams<'_, Self>) -> Result<IndexSegmentRef>;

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
        ops: &[(RowId, &WriteOp)],
        proj_cols: &[ColumnId],
        old_by_row: &BTreeMap<RowId, Vec<Value>>,
    ) -> (Vec<Self::RowChange>, Self::ChangeMeta);

    /// Whether `prepare_index_ops` output should be recorded in `PreparedSegCommit::by_index`.
    fn has_prepared_work(changes: &[Self::RowChange], _meta: &Self::ChangeMeta) -> bool {
        !changes.is_empty()
    }

    /// Builds a base `.seg` file at `at_ts` with bounded memory, tiered spill compaction, and
    /// chunk-boundary close checks (`ADR-0107`).
    #[allow(clippy::too_many_arguments)]
    fn build_base_segment(
        def: &IndexDef,
        spec: &Self::Spec,
        table_def: &TableDef,
        reader: &dyn TableReader,
        lsm_storage: Option<&LsmStorage>,
        executor: Option<&dyn Executor>,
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
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
pub(crate) struct PreparedSegCommit<F: SegmentFamily> {
    pub(crate) prepared_indexes: BTreeSet<IndexId>,
    pub(crate) by_index: Vec<(IndexId, Vec<F::RowChange>, F::ChangeMeta)>,
    pub(crate) prebuilt_deltas: Vec<(IndexId, F::Delta, F::PrebuiltMeta)>,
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
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_index.is_empty() && self.prebuilt_deltas.is_empty()
    }
}

/// Post-commit base-build lifecycle state for a segmented derived index (`ADR-0107`).
// mem-bounded: O(segments) staged delta segment handles
pub(crate) enum BuildState<F: SegmentFamily> {
    /// Initial base segment is installed; reads are served from `published`.
    Live,
    /// Initial base scan at `scan_ts` is actively running outside `CommitSection`.
    /// Concurrent commits `> scan_ts` buffer in `active`/`frozen`; when `frozen` grows,
    /// `spill_frozen_during_scan` flushes frozen deltas into `staged_deltas` temp `.seg` files so
    /// RAM stays bounded.
    ActiveScan {
        scan_ts: Timestamp,
        staged_deltas: Vec<(IndexSegmentRef, Arc<F::Reader>)>,
    },
    /// Previous build attempt failed transiently (e.g. `ENOSPC`). No `SnapshotPin` or buffered
    /// deltas are retained during backoff; background maintenance retries from a fresh snapshot
    /// once `next_retry` elapses.
    PendingRetry {
        next_retry: Option<MonoTime>,
        attempts: u32,
    },
}

impl<F: SegmentFamily> BuildState<F> {
    #[inline]
    pub(crate) fn is_live(&self) -> bool {
        matches!(self, Self::Live)
    }

    #[inline]
    pub(crate) fn is_active_scan(&self) -> bool {
        matches!(self, Self::ActiveScan { .. })
    }

    #[inline]
    pub(crate) fn is_pending_retry(&self) -> bool {
        matches!(self, Self::PendingRetry { .. })
    }
}

/// Mutable state of one live segmented index under its leaf mutex (never held across VFS I/O).
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(crate) struct SegmentIndexState<F: SegmentFamily> {
    pub(crate) base: Option<Arc<F::Reader>>,
    pub(crate) deltas: Vec<Arc<F::Reader>>,
    pub(crate) frozen: Vec<Arc<F::Delta>>,
    pub(crate) active: F::Delta,
    /// Highest timestamp durably covered by `base + deltas` in the manifest.
    pub(crate) replay_from: Timestamp,
    /// Minimum MVCC snapshot timestamp covered by this index.
    pub(crate) lower: Timestamp,
    /// Last commit timestamp applied to this index (or creation timestamp).
    pub(crate) upper: Timestamp,
    pub(crate) build_state: BuildState<F>,
    /// `true` after `DROP INDEX` / `DROP TABLE` (set inside `CommitSection` before any manifest
    /// `Remove` edit so concurrent flushes/builds can never resurrect a dropped index).
    pub(crate) dropped: bool,
    /// Resident delta bytes (`active + frozen`) last accounted into the store's `MemorySlot`.
    pub(crate) accounted_bytes: u64,
}

impl<F: SegmentFamily> SegmentIndexState<F> {
    pub(crate) fn current_delta_bytes(&self) -> u64 {
        let frozen_b: u64 = self.frozen.iter().map(|f| f.approx_bytes()).sum();
        self.active.approx_bytes().saturating_add(frozen_b)
    }

    pub(crate) fn snapshot(&self, def: &IndexDef, spec: &F::Spec) -> F::Snapshot {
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

    pub(crate) fn is_building(&self) -> bool {
        !self.build_state.is_live()
    }
}

/// Live handle for one segmented derived index (`ADR-0107`).
pub(crate) struct LiveSegmentIndex<F: SegmentFamily> {
    pub(crate) def: IndexDef,
    pub(crate) spec: F::Spec,
    /// Shared published snapshot for concurrent readers (`None` while building or dropped).
    published: RwLock<Option<Arc<F::Snapshot>>>,
    /// Serializes background flush, merge, checkpoint, and build install for this index.
    /// Lock order: `io_lock` (ascending `IndexId`) -> `manifest` -> `state`. Never takes `COMMIT`.
    io_lock: EngineMutex<()>,
    /// Leaf state mutex (in-memory only, never held across VFS I/O or manifest locks).
    pub(crate) state: Arc<EngineMutex<SegmentIndexState<F>>>,
    /// Notified when `build_state` transitions to `Live` or `dropped` to `true`.
    pub(crate) ready_cv: Arc<EngineCondvar>,
    /// Family-specific atomic counters (e.g., bitmap `dirty_inserts` / `unchanged_skips`).
    pub(crate) metrics: F::Metrics,
}

impl<F: SegmentFamily> LiveSegmentIndex<F> {
    fn new(def: IndexDef, spec: F::Spec, state: SegmentIndexState<F>) -> Self {
        let initial_pub = if state.is_building() || state.dropped {
            None
        } else {
            Some(Arc::new(state.snapshot(&def, &spec)))
        };
        let metrics = F::new_metrics(&spec);
        Self {
            def,
            spec,
            published: RwLock::new(initial_pub),
            io_lock: EngineMutex::new(()),
            state: Arc::new(EngineMutex::new(state)),
            ready_cv: Arc::new(EngineCondvar::new()),
            metrics,
        }
    }

    /// Acquires this index's I/O serialization mutex (must be taken in ascending `IndexId` order
    /// when locking multiple indexes, and never while holding `CommitSection`).
    pub(crate) fn lock_io(&self) -> EngineMutexGuard<'_, ()> {
        engine_lock(&self.io_lock)
    }

    /// Non-blocking `io_lock` acquisition for background maintenance.
    pub(crate) fn try_lock_io(&self) -> Option<EngineMutexGuard<'_, ()>> {
        match self.io_lock.try_lock() {
            Ok(g) => Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// O(1) concurrent load of the latest published snapshot.
    #[inline]
    pub(crate) fn load_snapshot(&self) -> Option<Arc<F::Snapshot>> {
        read(&self.published).clone()
    }

    /// Alias for [`Self::load_snapshot`] used by FTS query callers.
    #[inline]
    pub(crate) fn snapshot(&self) -> Option<Arc<F::Snapshot>> {
        self.load_snapshot()
    }

    /// Registers a clock-advance wake hook for `self.ready_cv` (`ADR-0017`).
    ///
    /// Acquires `self.state` before `notify_all` so a clock advance concurrent with the waiter's
    /// predicate check cannot lose its wakeup (safe from deadlock because `before_wait` always
    /// runs with `self.state` unlocked).
    fn register_clock_wake(&self, clock: &dyn crate::Clock) -> Arc<dyn Fn() + Send + Sync> {
        let state = Arc::clone(&self.state);
        let cv = Arc::clone(&self.ready_cv);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _guard = engine_lock(&state);
            cv.notify_all();
        });
        clock.on_advance(Arc::downgrade(&wake));
        wake
    }

    /// Waits for initial build to complete (returns `None` if dropped, closed, or parked in
    /// `PendingRetry`), routing wait slices through `clock.before_wait` and `clock.on_advance`.
    pub(crate) fn wait_ready(
        &self,
        clock: &dyn crate::Clock,
        closed: &dyn Fn() -> bool,
    ) -> Option<Arc<F::Snapshot>> {
        if let Some(snap) = self.load_snapshot() {
            return Some(snap);
        }
        let _wake = self.register_clock_wake(clock);
        loop {
            {
                let st = engine_lock(&self.state);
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
            let st = engine_lock(&self.state);
            if !st.build_state.is_active_scan() || st.dropped || closed() {
                break;
            }
            let (guard, _) = self
                .ready_cv
                .wait_timeout(st, slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(guard);
        }
        self.load_snapshot()
    }

    /// Parks on `ready_cv` until initial build completes, `timeout` elapses on `clock`, or
    /// `closed()` becomes true. Wakes immediately on `ready_cv.notify_all()` or clock advance.
    pub(crate) fn wait_ready_timeout(
        &self,
        timeout: Duration,
        clock: &dyn crate::Clock,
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
                let st = engine_lock(&self.state);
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
            let st = engine_lock(&self.state);
            if !st.build_state.is_active_scan() || st.dropped || closed() {
                break;
            }
            if clock.now() >= deadline {
                break;
            }
            let (guard, _) = self
                .ready_cv
                .wait_timeout(st, slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            drop(guard);
        }
        self.load_snapshot()
    }

    /// Returns `(lower, upper, replay_from, delta_count, frozen_count, delta_bytes, building, dropped)`.
    pub(crate) fn status(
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
        let st = engine_lock(&self.state);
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
    pub(crate) fn publish_locked(&self, st: &SegmentIndexState<F>) -> Option<Arc<F::Snapshot>> {
        let next = if st.is_building() || st.dropped {
            None
        } else {
            Some(Arc::new(st.snapshot(&self.def, &self.spec)))
        };
        std::mem::replace(&mut *write(&self.published), next)
    }
}

// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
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
/// (`ADR-0107`).
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
pub(crate) struct SegmentedIndexStore<F: SegmentFamily> {
    registry: RwLock<SegmentRegistry<F>>,
    cache: Arc<dyn SegmentCache>,
    max_delta_bytes: u64,
    total_delta_bytes: AtomicU64,
    /// Leaf mutex synchronizing `total_delta_bytes` updates to `memory_slot`.
    bytes_mu: EngineMutex<u64>,
    memory_slot: rizzdb_core::MemorySlot,
    /// Weak handles to live segment readers for deferred retirement (`ADR-0036`).
    open_readers: EngineMutex<BTreeMap<FileId, Weak<F::Reader>>>,
}

impl<F: SegmentFamily> SegmentedIndexStore<F> {
    pub(crate) fn new(
        cache: Arc<dyn SegmentCache>,
        max_delta_bytes: u64,
        memory_slot: rizzdb_core::MemorySlot,
    ) -> Self {
        let max_delta_bytes = max_delta_bytes.max(F::min_delta_bytes());
        Self {
            registry: RwLock::new(SegmentRegistry::default()),
            cache,
            max_delta_bytes,
            total_delta_bytes: AtomicU64::new(0),
            bytes_mu: EngineMutex::new(0),
            memory_slot,
            open_readers: EngineMutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn cache(&self) -> Arc<dyn SegmentCache> {
        Arc::clone(&self.cache)
    }

    pub(crate) fn max_delta_bytes(&self) -> u64 {
        self.max_delta_bytes
    }

    pub(crate) fn track_reader(&self, reader: &Arc<F::Reader>) {
        let mut map = engine_lock(&self.open_readers);
        map.insert(reader.file_id(), Arc::downgrade(reader));
    }

    pub(crate) fn defer_retire_owned(
        &self,
        queue: &RetireQueue,
        unreferenced: impl IntoIterator<Item = (FileId, FileKind)>,
    ) -> Vec<(FileId, FileKind)> {
        let mut leftover = Vec::new();
        let mut map = engine_lock(&self.open_readers);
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

    pub(crate) fn retire_unreferenced(
        &self,
        queue: &RetireQueue,
        unreferenced: impl IntoIterator<Item = (FileId, FileKind)>,
    ) {
        let leftover = self.defer_retire_owned(queue, unreferenced);
        if !leftover.is_empty() {
            queue.retire_all(leftover);
        }
    }

    #[inline]
    pub(crate) fn memory_bytes(&self) -> u64 {
        self.total_delta_bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn segment_metadata_bytes(&self) -> u64 {
        let mut total = 0u64;
        for live in self.all_indexes() {
            let st = engine_lock(&live.state);
            if let Some(b) = &st.base {
                total = total.saturating_add(b.metadata_bytes());
            }
            for d in &st.deltas {
                total = total.saturating_add(d.metadata_bytes());
            }
        }
        total
    }

    pub(crate) fn adjust_bytes(&self, before: u64, after: u64) {
        if before == after {
            return;
        }
        let mut total = engine_lock(&self.bytes_mu);
        *total = if after > before {
            total.saturating_add(after - before)
        } else {
            total.saturating_sub(before - after)
        };
        let now = *total;
        self.total_delta_bytes.store(now, Ordering::Relaxed);
        self.memory_slot.set(now);
    }

    pub(crate) fn largest_delta_index(
        &self,
        skip_locked_io: bool,
    ) -> Option<(IndexId, TableId, u64)> {
        let indexes = self.all_indexes();
        let mut best: Option<(IndexId, TableId, u64)> = None;
        for live in indexes {
            if skip_locked_io && live.try_lock_io().is_none() {
                continue;
            }
            let st = engine_lock(&live.state);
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

    pub(crate) fn freeze_active_for_budget(&self, index: IndexId) -> bool {
        let Some(live) = self.get(index) else {
            return false;
        };
        let old = {
            let mut st = engine_lock(&live.state);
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

    pub(crate) fn get(&self, index: IndexId) -> Option<Arc<LiveSegmentIndex<F>>> {
        read(&self.registry).by_id.get(&index).cloned()
    }

    pub(crate) fn indexes_of_table(&self, table: TableId) -> Vec<Arc<LiveSegmentIndex<F>>> {
        let reg = read(&self.registry);
        let Some(ids) = reg.by_table.get(&table) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| reg.by_id.get(id).cloned())
            .collect()
    }

    pub(crate) fn indexes_of(&self, table: TableId) -> Vec<Arc<LiveSegmentIndex<F>>> {
        self.indexes_of_table(table)
    }

    pub(crate) fn has_table_indexes(&self, table: TableId) -> bool {
        read(&self.registry)
            .by_table
            .get(&table)
            .is_some_and(|v| !v.is_empty())
    }

    pub(crate) fn has_unprepared_indexes(
        &self,
        written: &BTreeSet<TableId>,
        prepared: &PreparedSegCommit<F>,
    ) -> bool {
        let reg = read(&self.registry);
        for table in written {
            if let Some(ids) = reg.by_table.get(table) {
                for id in ids {
                    if !prepared.prepared_indexes.contains(id) {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(crate) fn note_replay_from_raised(&self, index: IndexId, replay_from: Timestamp) {
        if let Some(live) = self.get(index) {
            let mut st = engine_lock(&live.state);
            if !st.dropped {
                st.replay_from = st.replay_from.max(replay_from);
            }
        }
    }

    pub(crate) fn all_indexes(&self) -> Vec<Arc<LiveSegmentIndex<F>>> {
        read(&self.registry).by_id.values().cloned().collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_live(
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
            lower,
            upper,
            build_state: BuildState::Live,
            dropped: false,
            accounted_bytes: bytes,
        };
        self.insert_registry(def, spec, st, bytes)
    }

    /// Registers an index in `ActiveScan` mode (called inside `CommitSection` so concurrent
    /// commits `> at_ts` buffer in `active`/`frozen` while the base `.seg` is built outside
    /// `CommitSection`).
    pub(crate) fn register_building(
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
            dropped: false,
            accounted_bytes: 0,
        };
        self.insert_registry(def, spec, st, 0)
    }

    /// Registers an index in `PendingRetry` mode (e.g., after reopen hit `ENOSPC` during base
    /// rebuild): reads return `NotCovered`, no deltas are buffered in RAM, and background
    /// maintenance retries building from a fresh snapshot.
    pub(crate) fn register_pending_retry(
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
            build_state: BuildState::PendingRetry {
                next_retry: None,
                attempts: 0,
            },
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
        let mut reg = write(&self.registry);
        if let Some(old) = reg.by_id.insert(def.id, Arc::clone(&live)) {
            let old_st = engine_lock(&old.state);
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
    /// `Remove` edit so concurrent flushes/builds cannot resurrect a dropped index, `ADR-0107`).
    pub(crate) fn mark_dropped(&self, index: IndexId) {
        let Some(live) = self.get(index) else {
            return;
        };
        let old = {
            let mut st = engine_lock(&live.state);
            if st.dropped {
                return;
            }
            st.dropped = true;
            let old = live.publish_locked(&st);
            live.ready_cv.notify_all();
            old
        };
        drop(old);
    }

    /// Completes an `ActiveScan` build, installing `base` plus any `staged_deltas` written during
    /// the scan while preserving concurrent commits buffered in `active`/`frozen`.
    pub(crate) fn finish_building(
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
            let mut st = engine_lock(&live.state);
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
            st.build_state = BuildState::Live;
            let old = live.publish_locked(&st);
            live.ready_cv.notify_all();
            old
        };
        drop(old);
    }

    /// Transitions an `ActiveScan` index to `PendingRetry` after a transient build/install error,
    /// clearing any buffered deltas and staged temp `.seg` files so RAM stays 0 during backoff.
    pub(crate) fn park_pending_retry(
        &self,
        live: &LiveSegmentIndex<F>,
        vfs: &dyn Vfs,
        next_retry: Option<MonoTime>,
    ) {
        let (staged, old_snap) = {
            let mut st = engine_lock(&live.state);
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
    pub(crate) fn remove_with_vfs(
        &self,
        index: IndexId,
        vfs: Option<&dyn Vfs>,
    ) -> Option<Arc<LiveSegmentIndex<F>>> {
        let removed = {
            let mut reg = write(&self.registry);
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
            let mut st = engine_lock(&removed.state);
            st.dropped = true;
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
    pub(crate) fn prepare_for_writes<FDef, FReader>(
        &self,
        writes: &BTreeMap<(TableId, RowId), WriteOp>,
        read_ts: Timestamp,
        table_def: FDef,
        table_reader: FReader,
    ) -> Result<PreparedSegCommit<F>>
    where
        FDef: Fn(TableId) -> Result<Arc<TableDef>>,
        FReader: Fn(TableId) -> Result<Arc<dyn TableReader>>,
    {
        if writes.is_empty() {
            return Ok(PreparedSegCommit::default());
        }
        let mut by_table: BTreeMap<TableId, Vec<(RowId, &WriteOp)>> = BTreeMap::new();
        for (&(t, id), op) in writes {
            if matches!(op, WriteOp::Cancelled) {
                continue;
            }
            by_table.entry(t).or_default().push((id, op));
        }

        let mut prepared = PreparedSegCommit::default();
        for (table_id, ops) in by_table {
            let indexes = self.indexes_of_table(table_id);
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

            let mut need_old_ids: Vec<RowId> = Vec::new();
            for &(id, op) in &ops {
                match op {
                    WriteOp::Insert(_) | WriteOp::Cancelled => {}
                    WriteOp::Update(..) | WriteOp::Delete(..) => need_old_ids.push(id),
                    WriteOp::Patch(_, changed, ..) => {
                        if changed.iter().any(|c| proj_cols.binary_search(c).is_ok()) {
                            need_old_ids.push(id);
                        }
                    }
                }
            }

            let mut old_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
            if !need_old_ids.is_empty() {
                let reader = table_reader(table_id)?;
                const CHUNK: usize = 4_096;
                for chunk in need_old_ids.chunks(CHUNK) {
                    let batch = reader
                        .multi_get(
                            read_ts,
                            chunk,
                            Projection::Columns {
                                def: &def,
                                columns: &proj_cols,
                            },
                            crate::table::ReadCache::Fill,
                            None,
                        )?
                        .into_batch()
                        .expect("a projected read");
                    for (j, &rid) in batch.row_ids.iter().enumerate() {
                        let vals: Vec<Value> = batch.columns.iter().map(|col| col.get(j)).collect();
                        old_by_row.insert(rid, vals);
                    }
                }
            }

            self.prepare_table_with_preimages(
                &indexes,
                &ops,
                &def,
                &proj_cols,
                &old_by_row,
                &mut prepared,
            );
        }
        Ok(prepared)
    }

    /// Prepares deltas for one table using pre-fetched projected pre-images shared across all
    /// derived index families during `Txn::prepare()`.
    pub(crate) fn prepare_table_with_preimages(
        &self,
        indexes: &[Arc<LiveSegmentIndex<F>>],
        ops: &[(RowId, &WriteOp)],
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
                prepared.by_index.push((live.def.id, changes, meta));
            }
        }
    }

    /// Applies a prepared commit inside `CommitSection` (in-memory only, O(touched rows)).
    /// Auto-freezes `active` into `frozen` when `approx_bytes >= max_delta_bytes` (including
    /// during `ActiveScan` so `spill_frozen_during_scan` bounds RAM). Skips buffering when in
    /// `PendingRetry` (`ADR-0107`).
    pub(crate) fn apply_prepared(
        &self,
        commit_ts: Timestamp,
        prepared: PreparedSegCommit<F>,
    ) -> (Vec<Arc<F::Snapshot>>, bool) {
        if prepared.is_empty() {
            return (Vec::new(), false);
        }
        let reg = read(&self.registry);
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
            let mut st = engine_lock(&live.state);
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
            let mut st = engine_lock(&live.state);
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
    pub(crate) fn cap_gc_horizon(&self, table: TableId, horizon: Timestamp) -> (Timestamp, bool) {
        let indexes = self.indexes_of_table(table);
        if indexes.is_empty() {
            return (horizon, false);
        }
        let mut capped = horizon;
        let mut needs_flush = false;
        for live in indexes {
            let st = engine_lock(&live.state);
            if st.dropped || st.is_building() {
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

    /// Advances `lower` and prunes settled `dirty_by_ts` entries `<= version_horizon` from active
    /// in-memory deltas.
    pub(crate) fn prune_horizon(&self, version_horizon: Timestamp) {
        for live in self.all_indexes() {
            let old = {
                let mut st = engine_lock(&live.state);
                if st.dropped || st.is_building() {
                    continue;
                }
                let mut changed = false;
                if version_horizon > st.lower {
                    st.lower = version_horizon;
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
    pub(crate) fn install_recovered(&self, recovered: Vec<RecoveredSegLive<F>>) {
        for r in recovered {
            if r.pending_retry {
                self.register_pending_retry(r.def, r.spec, r.replay_from);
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

/// Object-safe facade over [`SegmentedIndexStore<F>`] (`ADR-0107`) so engine-level loops
/// (`EngineInner::derived_stores()`) drive all 3 derived `.seg` families uniformly.
pub(crate) trait DerivedIndexStore: Send + Sync {
    fn memory_bytes(&self) -> u64;
    fn segment_metadata_bytes(&self) -> u64;
    fn contains(&self, id: IndexId) -> bool;
    fn all_index_ids(&self) -> Vec<IndexId>;
    fn largest_delta_index(&self, skip_locked_io: bool) -> Option<(IndexId, TableId, u64)>;
    fn freeze_active_for_budget(&self, id: IndexId) -> bool;
    fn cap_gc_horizon(&self, table: TableId, horizon: Timestamp) -> (Timestamp, bool);
    fn prune_horizon(&self, version_horizon: Timestamp);
    fn defer_retire_owned(
        &self,
        queue: &RetireQueue,
        unreferenced: Vec<(FileId, FileKind)>,
    ) -> Vec<(FileId, FileKind)>;
    fn mark_dropped(&self, id: IndexId);
    fn remove_index(&self, id: IndexId, vfs: Option<&dyn Vfs>);
    fn note_replay_from_raised(&self, id: IndexId, replay_from: Timestamp);
    fn maintain_one_by_id(
        &self,
        id: IndexId,
        engine: &EngineInner,
        version_horizon: Timestamp,
    ) -> Result<bool>;
    fn maintain_step_all(&self, engine: &EngineInner, version_horizon: Timestamp) -> Result<bool>;
    fn flush_all_for_close(
        &self,
        close_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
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
        read(&self.registry).by_id.keys().copied().collect()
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

    fn maintain_one_by_id(
        &self,
        id: IndexId,
        engine: &EngineInner,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let Some(live) = self.get(id) else {
            return Ok(false);
        };
        if engine_lock(&live.state).build_state.is_pending_retry() {
            return engine.retry_pending_seg_build(self, &live);
        }
        self.maintain_one(
            &live,
            engine.vfs.as_ref(),
            &engine.checkpoint.manifest,
            &engine.lsm_env,
            version_horizon,
        )
    }

    fn maintain_step_all(&self, engine: &EngineInner, version_horizon: Timestamp) -> Result<bool> {
        let mut did_work = false;
        for live in self.all_indexes() {
            if engine_lock(&live.state).build_state.is_pending_retry() {
                if engine.retry_pending_seg_build(self, &live)? {
                    did_work = true;
                }
                continue;
            }
            if self.maintain_one(
                &live,
                engine.vfs.as_ref(),
                &engine.checkpoint.manifest,
                &engine.lsm_env,
                version_horizon,
            )? {
                did_work = true;
            }
        }
        Ok(did_work)
    }

    fn flush_all_for_close(
        &self,
        close_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        version_horizon: Timestamp,
    ) -> Result<()> {
        SegmentedIndexStore::flush_all_for_close(self, close_ts, vfs, manifest, version_horizon)
    }
}

/// Removes an uncommitted temp `.seg` file on disk (best-effort cleanup).
pub(crate) fn remove_seg_file(vfs: &dyn Vfs, file_id: FileId) {
    let _ = vfs.remove(&file_name(file_id, FileKind::IndexSegment));
}

#[cfg(test)]
mod wait_ready_tests {
    use super::*;
    use crate::Clock;
    use crate::bitmap_segments::BitmapFamily;

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn wait_ready_timeout_parks_and_wakes_immediately_on_notify() {
        let clock = crate::SystemClock::new();
        let def = IndexDef::bitmap(
            IndexId::new(1),
            "idx_test",
            TableId::new(1),
            ColumnId::new(0),
        );
        let state = SegmentIndexState::<BitmapFamily> {
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: BitmapFamily::empty_delta(&Vec::new()),
            replay_from: Timestamp::ZERO,
            lower: Timestamp::ZERO,
            upper: Timestamp::ZERO,
            build_state: BuildState::ActiveScan {
                scan_ts: Timestamp::ZERO,
                staged_deltas: Vec::new(),
            },
            dropped: false,
            accounted_bytes: 0,
        };
        let live = Arc::new(LiveSegmentIndex::<BitmapFamily>::new(
            def,
            Vec::new(),
            state,
        ));
        // 1. Timeout expires promptly when still building and not notified.
        let t0 = clock.now();
        let none = live.wait_ready_timeout(Duration::from_millis(20), &clock, &|| false);
        assert!(none.is_none());
        let elapsed = clock.now().saturating_since(t0);
        assert!(
            elapsed >= Duration::from_millis(15) && elapsed < Duration::from_secs(2),
            "unexpected timeout wait duration: {elapsed:?}"
        );

        // 2. Wakes immediately when build completes and notifies `ready_cv`.
        let live_bg = Arc::clone(&live);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            let mut st = engine_lock(&live_bg.state);
            st.build_state = BuildState::Live;
            let snap = Arc::new(st.snapshot(&live_bg.def, &live_bg.spec));
            *write(&live_bg.published) = Some(snap);
            drop(st);
            live_bg.ready_cv.notify_all();
        });

        let t1 = clock.now();
        let got = live.wait_ready_timeout(Duration::from_secs(5), &clock, &|| false);
        let wake_elapsed = clock.now().saturating_since(t1);
        handle.join().unwrap();
        assert!(got.is_some(), "expected snapshot after ready_cv wakeup");
        assert!(
            wake_elapsed < Duration::from_secs(1),
            "wait_ready_timeout should wake immediately on notify, took {wake_elapsed:?}"
        );
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn wait_ready_timeout_routes_through_clock_before_wait_and_on_advance() {
        let vfs = rizzdb_log::SimVfs::new(42);
        vfs.halt_after(0);
        let _ = vfs.list();
        assert!(vfs.halted());
        let clock = crate::testing::SimHaltClock::with_step(vfs, Duration::from_secs(5));
        let def = IndexDef::bitmap(
            IndexId::new(2),
            "idx_halt",
            TableId::new(1),
            ColumnId::new(0),
        );
        let state = SegmentIndexState::<BitmapFamily> {
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: BitmapFamily::empty_delta(&Vec::new()),
            replay_from: Timestamp::ZERO,
            lower: Timestamp::ZERO,
            upper: Timestamp::ZERO,
            build_state: BuildState::ActiveScan {
                scan_ts: Timestamp::ZERO,
                staged_deltas: Vec::new(),
            },
            dropped: false,
            accounted_bytes: 0,
        };
        let live = LiveSegmentIndex::<BitmapFamily>::new(def, Vec::new(), state);
        let wall = std::time::Instant::now();
        let got = live.wait_ready_timeout(Duration::from_secs(60), &*clock, &|| false);
        assert!(got.is_none());
        assert!(
            wall.elapsed() < Duration::from_secs(1),
            "60s timeout on halted SimHaltClock must resolve via before_wait without sleeping, took {:?}",
            wall.elapsed()
        );
    }
}
