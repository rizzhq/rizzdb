//! Engine-managed segmented bitmap & facet index store (`ADR-0083`).
//!
//! Replaces the resident `IndexWriter` + `.idx` lifecycle for `IndexKind::Bitmap` with:
//! - Bounded in-memory signed deltas (`BitmapDelta`) tracked in `MemoryManager` (`WriteBuffer`);
//! - Immutable `.seg` files (`FileKind::IndexSegment`) registered in `ManifestV2::index_segments`;
//! - Shared `BlockCache` reads (`BlockCacheAdapter` implementing `SegmentCache`);
//! - Wait-free O(1) snapshot capture (`RootCell<BitmapSnapshot>`) on every read;
//! - Background delta flush & merge (`MAX_DELTA_SEGMENTS = 4`, 2% base-merge threshold) with
//!   file retirement through `LsmEnv::retire` and GC horizon coordination.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use rizzdb_core::{
    ColumnId, IndexDef, IndexId, Result, Row, RowId, TableDef, TableId, Timestamp, Value,
};
use rizzdb_index::segment::bitmap::{BitmapSegmentExpect, BitmapSegmentReader, PositionHeader};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::delta::{BitmapDelta, BitmapRowChange};
use rizzdb_index::segment::eval::BitmapSnapshot;
use rizzdb_index::segment::merge::{
    MergePlan, flush_delta_to_segment, merge_bitmap_segments, plan_merge,
};
use rizzdb_log::Vfs;
use rizzdb_log::checkpoint::{Checkpointer, RetireQueue};
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::{
    EditOp, IndexSegmentFamily, IndexSegmentRef, IndexSegmentsEdit, IndexSegmentsEntry,
    ManifestEdit,
};
use rizzdb_sync::sync::{
    EngineCondvar, EngineMutex, EngineMutexGuard, RwLock, engine_lock, read, write,
};

use crate::authority::lock_manifest;
use crate::lsm::LsmEnv;
use crate::table::{Projection, RowIdRange, TableReader};
use crate::txn::WriteOp;

/// Default maximum in-memory delta size per bitmap index before freezing for flush (4 MiB).
pub(crate) const DEFAULT_MAX_DELTA_BYTES: u64 = 4 * 1024 * 1024;
/// Minimum allowed delta cap (used under tiny memtable settings / tests).
const MIN_MAX_DELTA_BYTES: u64 = 64 * 1024;

/// Bridges `rizzdb_lsm::BlockCache` and the shared `rizzdb_log::FilePool` (`ADR-0106`) to
/// `rizzdb_index::segment::cache::SegmentCache` without introducing a crate edge between
/// `rizzdb-index` and `rizzdb-lsm`.
#[derive(Debug)]
pub(crate) struct BlockCacheAdapter {
    cache: Arc<rizzdb_lsm::BlockCache>,
    file_pool: Arc<rizzdb_log::FilePool>,
}

impl BlockCacheAdapter {
    pub(crate) fn new(
        cache: Arc<rizzdb_lsm::BlockCache>,
        file_pool: Arc<rizzdb_log::FilePool>,
    ) -> Self {
        Self { cache, file_pool }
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

    fn file_pool(&self) -> Option<Arc<rizzdb_log::FilePool>> {
        Some(Arc::clone(&self.file_pool))
    }
}

/// Prepared signed bitmap changes for one transaction, computed outside the commit lock.
#[derive(Clone, Debug, Default)]
pub(crate) struct PreparedBitmapCommit {
    /// Set of bitmap index IDs observed on the written tables when preparation ran.
    pub(crate) prepared_indexes: BTreeSet<IndexId>,
    pub(crate) by_index: Vec<(IndexId, Vec<BitmapRowChange>, Vec<u64>)>,
    /// Compact Roaring-compressed deltas built chunk-by-chunk for spilled/chunked commits
    /// `(index, delta, unchanged_skips, dirty_inserts)`.
    pub(crate) prebuilt_deltas: Vec<(IndexId, BitmapDelta, Vec<u64>, Vec<u64>)>,
}

impl PreparedBitmapCommit {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_index.is_empty() && self.prebuilt_deltas.is_empty()
    }
}

/// Mutable state of one live bitmap index under its leaf mutex (never held across VFS I/O).
struct BitmapIndexState {
    base: Option<Arc<BitmapSegmentReader>>,
    deltas: Vec<Arc<BitmapSegmentReader>>,
    frozen: Vec<Arc<BitmapDelta>>,
    active: BitmapDelta,
    /// Highest timestamp durably covered by `base + deltas` in the manifest.
    replay_from: Timestamp,
    /// Minimum MVCC snapshot timestamp covered by this index.
    lower: Timestamp,
    /// Last commit timestamp applied to this index (or creation timestamp).
    upper: Timestamp,
    /// `true` while initial `CREATE BITMAP INDEX` backfill is still running.
    building: bool,
    /// `true` after `DROP INDEX` / `DROP TABLE`.
    dropped: bool,
    /// Resident delta bytes (`active + frozen`) last accounted into the store's `MemorySlot`.
    accounted_bytes: u64,
}

impl BitmapIndexState {
    fn current_delta_bytes(&self) -> u64 {
        let frozen_b: u64 = self.frozen.iter().map(|f| f.approx_bytes()).sum();
        self.active.approx_bytes().saturating_add(frozen_b)
    }

    fn snapshot(&self, def: &IndexDef, positions: &[PositionHeader]) -> BitmapSnapshot {
        BitmapSnapshot {
            index: def.id,
            table: def.table,
            positions: positions.to_vec(),
            base: self.base.clone(),
            deltas: self.deltas.clone(),
            frozen: self.frozen.clone(),
            active: self.active.clone(),
            lower: self.lower,
            upper: self.upper,
        }
    }
}

/// Live handle for one segmented bitmap index (`ADR-0083`).
pub(crate) struct LiveBitmapIndex {
    pub(crate) def: IndexDef,
    pub(crate) positions: Vec<PositionHeader>,
    /// Shared published snapshot for concurrent readers (`None` while `building` or `dropped`).
    published: RwLock<Option<Arc<BitmapSnapshot>>>,
    /// Serializes background flush, merge, and checkpoint segment writes for this index.
    /// Lock order: `io_lock` (ascending `IndexId`) -> `manifest` -> `state`. Never takes `COMMIT`.
    io_lock: EngineMutex<()>,
    /// Leaf state mutex (in-memory only, never held across VFS I/O or manifest locks).
    state: EngineMutex<BitmapIndexState>,
    /// Notified when `building` transitions to `false` or `dropped` to `true`.
    ready_cv: EngineCondvar,
    /// Per-position count of row mutations applied to this index's dirty sets.
    pub(crate) dirty_inserts: Vec<AtomicU64>,
    /// Per-position count of full-row updates skipped because the indexed value did not change.
    pub(crate) unchanged_skips: Vec<AtomicU64>,
}

impl LiveBitmapIndex {
    fn new(def: IndexDef, positions: Vec<PositionHeader>, state: BitmapIndexState) -> Self {
        let initial_pub = if state.building || state.dropped {
            None
        } else {
            Some(Arc::new(state.snapshot(&def, &positions)))
        };
        let n = positions.len();
        Self {
            def,
            positions,
            published: RwLock::new(initial_pub),
            io_lock: EngineMutex::new(()),
            state: EngineMutex::new(state),
            ready_cv: EngineCondvar::new(),
            dirty_inserts: (0..n).map(|_| AtomicU64::new(0)).collect(),
            unchanged_skips: (0..n).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    /// Acquires this index's I/O serialization mutex (must be taken in ascending `IndexId` order
    /// when locking multiple indexes, and never while holding `CommitSection`).
    pub(crate) fn lock_io(&self) -> EngineMutexGuard<'_, ()> {
        engine_lock(&self.io_lock)
    }

    /// Non-blocking `io_lock` acquisition for background maintenance (returns `None` when a
    /// checkpoint or `CREATE INDEX` install already holds this index's `io_lock`).
    pub(crate) fn try_lock_io(&self) -> Option<EngineMutexGuard<'_, ()>> {
        match self.io_lock.try_lock() {
            Ok(g) => Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// O(1) concurrent load of the latest published [`BitmapSnapshot`].
    #[inline]
    pub(crate) fn load_snapshot(&self) -> Option<Arc<BitmapSnapshot>> {
        read(&self.published).clone()
    }

    /// Waits briefly for initial `building` to complete (used by forced reads & `wait_for_index`).
    pub(crate) fn wait_ready(&self, closed: &dyn Fn() -> bool) -> Option<Arc<BitmapSnapshot>> {
        if let Some(snap) = self.load_snapshot() {
            return Some(snap);
        }
        let mut st = engine_lock(&self.state);
        while st.building && !st.dropped && !closed() {
            let (guard, _) = self
                .ready_cv
                .wait_timeout(st, std::time::Duration::from_millis(5))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st = guard;
        }
        drop(st);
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
            st.building,
            st.dropped,
        )
    }

    /// Publishes a fresh snapshot from `st`, returning any old snapshot to drop outside locks.
    fn publish_locked(&self, st: &BitmapIndexState) -> Option<Arc<BitmapSnapshot>> {
        let next = if st.building || st.dropped {
            None
        } else {
            Some(Arc::new(st.snapshot(&self.def, &self.positions)))
        };
        std::mem::replace(&mut *write(&self.published), next)
    }

    /// Extracts codes for every position of this index from `row`.
    pub(crate) fn extract_codes(&self, table: &TableDef, row: &Row) -> Vec<Value> {
        self.def
            .bitmap_positions()
            .iter()
            .map(|p| p.code_of(row.slot(table, p.column)))
            .collect()
    }
}

#[derive(Default)]
struct BitmapRegistry {
    by_id: BTreeMap<IndexId, Arc<LiveBitmapIndex>>,
    by_table: BTreeMap<TableId, Vec<IndexId>>,
}

/// Engine-wide registry and lifecycle coordinator for segmented bitmap indexes (`ADR-0083`).
pub(crate) struct BitmapSegmentStore {
    registry: RwLock<BitmapRegistry>,
    cache: Arc<dyn SegmentCache>,
    max_delta_bytes: u64,
    total_delta_bytes: AtomicU64,
    /// Leaf mutex synchronizing `total_delta_bytes` updates to `memory_slot`.
    bytes_mu: EngineMutex<u64>,
    memory_slot: Option<rizzdb_core::MemorySlot>,
    /// Weak handles to live `BitmapSegmentReader`s for deferred retirement (`ADR-0036`).
    open_readers: EngineMutex<BTreeMap<FileId, Weak<BitmapSegmentReader>>>,
}

impl BitmapSegmentStore {
    /// Creates an empty store backed by `cache` (`BlockCache`), with delta flush threshold
    /// derived from `memtable_bytes` and optional `MemoryManager` write-buffer slot.
    pub(crate) fn new(
        cache: Arc<rizzdb_lsm::BlockCache>,
        file_pool: Arc<rizzdb_log::FilePool>,
        memtable_bytes: u64,
        memory_slot: Option<rizzdb_core::MemorySlot>,
    ) -> Self {
        let max_delta_bytes =
            (memtable_bytes / 2).clamp(MIN_MAX_DELTA_BYTES, DEFAULT_MAX_DELTA_BYTES);
        Self {
            registry: RwLock::new(BitmapRegistry::default()),
            cache: Arc::new(BlockCacheAdapter::new(cache, file_pool)),
            max_delta_bytes,
            total_delta_bytes: AtomicU64::new(0),
            bytes_mu: EngineMutex::new(0),
            memory_slot,
            open_readers: EngineMutex::new(BTreeMap::new()),
        }
    }

    /// Shared [`SegmentCache`] (bridged to `BlockCache`).
    pub(crate) fn cache(&self) -> Arc<dyn SegmentCache> {
        Arc::clone(&self.cache)
    }

    /// Records a newly opened reader for deferred retirement tracking (`ADR-0036`).
    pub(crate) fn track_reader(&self, reader: &Arc<BitmapSegmentReader>) {
        let mut map = engine_lock(&self.open_readers);
        map.insert(reader.file_ref().id, Arc::downgrade(reader));
    }

    /// Claims deferred retirement for any unreferenced `IndexSegment` held by a live
    /// `BitmapSegmentReader`, returning all unclaimed files for downstream stores or immediate
    /// retirement (`ADR-0036`).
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

    /// Routes unreferenced manifest files through deferred retirement for any `IndexSegment`
    /// still held by an active `BitmapSegmentReader`, retiring all other files immediately.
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

    /// Total resident in-memory delta bytes across all live bitmap indexes.
    #[inline]
    pub(crate) fn memory_bytes(&self) -> u64 {
        self.total_delta_bytes.load(Ordering::Relaxed)
    }

    fn adjust_bytes(&self, before: u64, after: u64) {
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
        if let Some(slot) = &self.memory_slot {
            slot.set(now);
        }
    }

    /// Returns `(index_id, table_id, delta_bytes)` for the live non-building bitmap index holding
    /// the largest non-empty in-memory delta (`active + frozen`). When `skip_locked_io` is set
    /// (re-entrant checkpoint hook on the checkpoint thread), skips indexes whose `io_lock` is
    /// already held so the hook never self-deadlocks waiting on its own outer checkpoint.
    pub(crate) fn largest_delta_index(
        &self,
        skip_locked_io: bool,
    ) -> Option<(IndexId, TableId, u64)> {
        let indexes: Vec<Arc<LiveBitmapIndex>> =
            read(&self.registry).by_id.values().cloned().collect();
        let mut best: Option<(IndexId, TableId, u64)> = None;
        for live in indexes {
            if skip_locked_io && live.try_lock_io().is_none() {
                continue;
            }
            let st = engine_lock(&live.state);
            if st.dropped || st.building {
                continue;
            }
            let bytes = st.current_delta_bytes();
            if bytes > 0 && best.is_none_or(|(_, _, b)| bytes > b) {
                best = Some((live.def.id, live.def.table, bytes));
            }
        }
        best
    }

    /// Freezes the active delta of `index` into `frozen` when nothing is frozen yet so background
    /// or inline index maintenance can flush it under `IndexDelta` share pressure (`ADR-0088`).
    pub(crate) fn freeze_active_for_budget(&self, index: IndexId) -> bool {
        let Some(live) = self.get(index) else {
            return false;
        };
        let old = {
            let mut st = engine_lock(&live.state);
            if st.dropped || st.building || !st.frozen.is_empty() || st.active.is_empty() {
                return false;
            }
            let frozen =
                std::mem::replace(&mut st.active, BitmapDelta::empty(live.positions.len()));
            st.frozen.push(Arc::new(frozen));
            live.publish_locked(&st)
        };
        drop(old);
        true
    }

    /// Looks up one live bitmap index by id.
    pub(crate) fn get(&self, index: IndexId) -> Option<Arc<LiveBitmapIndex>> {
        read(&self.registry).by_id.get(&index).cloned()
    }

    /// All live bitmap indexes on `table`.
    pub(crate) fn indexes_of_table(&self, table: TableId) -> Vec<Arc<LiveBitmapIndex>> {
        let reg = read(&self.registry);
        let Some(ids) = reg.by_table.get(&table) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| reg.by_id.get(id).cloned())
            .collect()
    }

    /// Whether `table` has any live bitmap indexes.
    pub(crate) fn has_table_indexes(&self, table: TableId) -> bool {
        read(&self.registry)
            .by_table
            .get(&table)
            .is_some_and(|v| !v.is_empty())
    }

    /// Returns `true` if any table in `written` has a live bitmap index that was created after
    /// `prepared` was computed (checked inside `CommitSection` before WAL append).
    pub(crate) fn has_unprepared_indexes(
        &self,
        written: &BTreeSet<TableId>,
        prepared: &PreparedBitmapCommit,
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

    /// Updates in-memory `replay_from` after a direct bulk-load raises `index_segments` in the
    /// manifest.
    pub(crate) fn note_replay_from_raised(&self, index: IndexId, replay_from: Timestamp) {
        if let Some(live) = self.get(index) {
            let mut st = engine_lock(&live.state);
            if !st.dropped {
                st.replay_from = st.replay_from.max(replay_from);
            }
        }
    }

    /// All live bitmap indexes across all tables (sorted by ascending `IndexId`).
    pub(crate) fn all_indexes(&self) -> Vec<Arc<LiveBitmapIndex>> {
        read(&self.registry).by_id.values().cloned().collect()
    }

    /// Registers a fully loaded or empty bitmap index.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_live(
        &self,
        def: IndexDef,
        positions: Vec<PositionHeader>,
        base: Option<Arc<BitmapSegmentReader>>,
        deltas: Vec<Arc<BitmapSegmentReader>>,
        active: BitmapDelta,
        replay_from: Timestamp,
        lower: Timestamp,
        upper: Timestamp,
    ) -> Arc<LiveBitmapIndex> {
        if let Some(b) = &base {
            self.track_reader(b);
        }
        for d in &deltas {
            self.track_reader(d);
        }
        let bytes = active.approx_bytes();
        let st = BitmapIndexState {
            base,
            deltas,
            frozen: Vec::new(),
            active,
            replay_from,
            lower,
            upper,
            building: false,
            dropped: false,
            accounted_bytes: bytes,
        };
        let live = Arc::new(LiveBitmapIndex::new(def.clone(), positions, st));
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

    /// Registers a bitmap index in `building` mode (concurrent commits `> at_ts` buffer in its
    /// `active` delta while the initial base `.seg` is built outside `CommitSection`).
    pub(crate) fn register_building(
        &self,
        def: IndexDef,
        positions: Vec<PositionHeader>,
        at_ts: Timestamp,
    ) -> Arc<LiveBitmapIndex> {
        let num_pos = positions.len();
        let st = BitmapIndexState {
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: BitmapDelta::empty(num_pos),
            replay_from: at_ts,
            lower: at_ts,
            upper: at_ts,
            building: true,
            dropped: false,
            accounted_bytes: 0,
        };
        let live = Arc::new(LiveBitmapIndex::new(def.clone(), positions, st));
        let mut reg = write(&self.registry);
        reg.by_id.insert(def.id, Arc::clone(&live));
        let entry = reg.by_table.entry(def.table).or_default();
        if !entry.contains(&def.id) {
            entry.push(def.id);
        }
        live
    }

    /// Completes initial backfill for a `building` index, installing `base` while preserving any
    /// concurrent commits `> at_ts` already buffered in `active`/`frozen`.
    pub(crate) fn finish_building(
        &self,
        live: &LiveBitmapIndex,
        base: Option<Arc<BitmapSegmentReader>>,
        replay_from: Timestamp,
    ) {
        if let Some(b) = &base {
            self.track_reader(b);
        }
        let old = {
            let mut st = engine_lock(&live.state);
            if st.dropped {
                return;
            }
            st.base = base;
            st.replay_from = st.replay_from.max(replay_from);
            st.upper = st.upper.max(replay_from);
            st.building = false;
            let old = live.publish_locked(&st);
            live.ready_cv.notify_all();
            old
        };
        drop(old);
    }

    /// Marks an index dropped and removes it from the registry.
    pub(crate) fn remove(&self, index: IndexId) -> Option<Arc<LiveBitmapIndex>> {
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
        let old = {
            let mut st = removed
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.dropped = true;
            let prev_b = st.accounted_bytes;
            st.base = None;
            st.deltas.clear();
            st.frozen.clear();
            st.active = BitmapDelta::empty(removed.positions.len());
            st.accounted_bytes = 0;
            self.adjust_bytes(prev_b, 0);
            let old = removed.publish_locked(&st);
            removed.ready_cv.notify_all();
            old
        };
        drop(old);
        Some(removed)
    }

    /// Prepares signed [`BitmapRowChange`] batches outside `CommitSection` for every touched
    /// table that has live bitmap indexes. Reads ONLY the bitmap-indexed columns of updated or
    /// deleted rows at `read_ts` (0 storage reads for inserts, 0 reads for patches not touching
    /// indexed columns, 0 reads for tables without bitmap indexes).
    pub(crate) fn prepare_for_writes<FDef, FReader>(
        &self,
        writes: &BTreeMap<(TableId, RowId), WriteOp>,
        read_ts: Timestamp,
        table_def: FDef,
        table_reader: FReader,
    ) -> Result<PreparedBitmapCommit>
    where
        FDef: Fn(TableId) -> Result<Arc<TableDef>>,
        FReader: Fn(TableId) -> Result<Arc<dyn TableReader>>,
    {
        if writes.is_empty() {
            return Ok(PreparedBitmapCommit::default());
        }
        // Group writes by table, skipping tables without live bitmap indexes.
        let mut by_table: BTreeMap<TableId, Vec<(RowId, &WriteOp)>> = BTreeMap::new();
        for (&(t, id), op) in writes {
            if matches!(op, WriteOp::Cancelled) {
                continue;
            }
            by_table.entry(t).or_default().push((id, op));
        }

        let mut prepared = PreparedBitmapCommit::default();
        for (table_id, ops) in by_table {
            let indexes = self.indexes_of_table(table_id);
            if indexes.is_empty() {
                continue;
            }
            let def = table_def(table_id)?;
            // Union of all bitmap-indexed columns on this table (sorted ascending for projection).
            let mut col_set: BTreeSet<ColumnId> = BTreeSet::new();
            for live in &indexes {
                for p in live.def.bitmap_positions() {
                    col_set.insert(p.column);
                }
            }
            let proj_cols: Vec<ColumnId> = col_set.into_iter().collect();

            // Collect RowIds whose pre-image is needed at `read_ts`.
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

            // Projected batch read of pre-image values at `read_ts` (single call per table).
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

    /// Prepares bitmap deltas for one table using pre-fetched projected pre-images shared across
    /// all derived index families during `Txn::prepare()`.
    pub(crate) fn prepare_table_with_preimages(
        &self,
        indexes: &[Arc<LiveBitmapIndex>],
        ops: &[(RowId, &WriteOp)],
        def: &TableDef,
        proj_cols: &[ColumnId],
        old_by_row: &BTreeMap<RowId, Vec<Value>>,
        prepared: &mut PreparedBitmapCommit,
    ) {
        for live in indexes {
            prepared.prepared_indexes.insert(live.def.id);
            let positions = live.def.bitmap_positions();
            let pos_proj_idx: Vec<usize> = positions
                .iter()
                .map(|p| {
                    proj_cols
                        .binary_search(&p.column)
                        .expect("bitmap column in projection")
                })
                .collect();
            let mut changes = Vec::with_capacity(ops.len());
            let mut skips = vec![0u64; positions.len()];
            for &(id, op) in ops {
                if let WriteOp::Patch(_, changed, ..) = op
                    && !positions.iter().any(|p| changed.contains(&p.column))
                {
                    continue;
                }
                let old_codes = match op {
                    WriteOp::Insert(_) | WriteOp::Cancelled => None,
                    WriteOp::Update(..) | WriteOp::Patch(..) | WriteOp::Delete(..) => {
                        old_by_row.get(&id).map(|vals| {
                            positions
                                .iter()
                                .zip(&pos_proj_idx)
                                .map(|(p, &pi)| p.code_of(&vals[pi]))
                                .collect::<Vec<Value>>()
                        })
                    }
                };
                let new_codes = match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                        Some(live.extract_codes(def, row))
                    }
                    WriteOp::Delete(..) | WriteOp::Cancelled => None,
                };
                if let (Some(o), Some(n)) = (&old_codes, &new_codes) {
                    for (p_idx, (ov, nv)) in o.iter().zip(n.iter()).enumerate() {
                        if ov == nv {
                            skips[p_idx] += 1;
                        }
                    }
                }
                if old_codes == new_codes {
                    continue;
                }
                changes.push(BitmapRowChange {
                    row_seq: id.sequence,
                    old_codes,
                    new_codes,
                });
            }
            if !changes.is_empty() || skips.iter().any(|&s| s > 0) {
                prepared.by_index.push((live.def.id, changes, skips));
            }
        }
    }

    /// Applies a prepared commit inside `CommitSection` (in-memory only, O(touched rows)).
    /// Auto-freezes `active` into `frozen` when `active.approx_bytes() >= max_delta_bytes`.
    /// Returns `(retired_snapshots_to_drop_outside_commit_lock, needs_maintenance)`.
    pub(crate) fn apply_prepared(
        &self,
        commit_ts: Timestamp,
        prepared: PreparedBitmapCommit,
    ) -> (Vec<Arc<BitmapSnapshot>>, bool) {
        if prepared.is_empty() {
            return (Vec::new(), false);
        }
        let reg = read(&self.registry);
        let mut retired = Vec::with_capacity(prepared.by_index.len());
        let mut needs_maint = false;
        for (idx_id, changes, skips) in prepared.by_index {
            let Some(live) = reg.by_id.get(&idx_id) else {
                continue;
            };
            for (p_idx, &s) in skips.iter().enumerate() {
                if s > 0
                    && let Some(c) = live.unchanged_skips.get(p_idx)
                {
                    c.fetch_add(s, Ordering::Relaxed);
                }
            }
            if changes.is_empty() {
                continue;
            }
            for ch in &changes {
                for p_idx in 0..live.positions.len() {
                    let old_v = ch.old_codes.as_ref().map(|v| &v[p_idx]);
                    let new_v = ch.new_codes.as_ref().map(|v| &v[p_idx]);
                    if old_v != new_v {
                        live.dirty_inserts[p_idx].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            let mut st = engine_lock(&live.state);
            if st.dropped {
                continue;
            }
            st.active.apply_batch(commit_ts, &changes);
            st.upper = st.upper.max(commit_ts);
            if !st.building && st.active.approx_bytes() >= self.max_delta_bytes {
                let frozen =
                    std::mem::replace(&mut st.active, BitmapDelta::empty(live.positions.len()));
                st.frozen.push(Arc::new(frozen));
                needs_maint = true;
            }
            let new_bytes = st.current_delta_bytes();
            let old_bytes = st.accounted_bytes;
            st.accounted_bytes = new_bytes;
            self.adjust_bytes(old_bytes, new_bytes);
            if let Some(old_snap) = live.publish_locked(&st) {
                retired.push(old_snap);
            }
        }
        for (idx_id, delta, skips, dirty_inserts) in prepared.prebuilt_deltas {
            let Some(live) = reg.by_id.get(&idx_id) else {
                continue;
            };
            for (p_idx, &s) in skips.iter().enumerate() {
                if s > 0
                    && let Some(c) = live.unchanged_skips.get(p_idx)
                {
                    c.fetch_add(s, Ordering::Relaxed);
                }
            }
            for (p_idx, &d) in dirty_inserts.iter().enumerate() {
                if d > 0
                    && let Some(c) = live.dirty_inserts.get(p_idx)
                {
                    c.fetch_add(d, Ordering::Relaxed);
                }
            }
            if delta.is_empty() {
                continue;
            }
            let mut st = engine_lock(&live.state);
            if st.dropped {
                continue;
            }
            if !st.active.is_empty() {
                let prev =
                    std::mem::replace(&mut st.active, BitmapDelta::empty(live.positions.len()));
                st.frozen.push(Arc::new(prev));
                needs_maint = true;
            }
            if !st.building && delta.approx_bytes() >= self.max_delta_bytes {
                st.frozen.push(Arc::new(delta));
                needs_maint = true;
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

    /// Freezes active non-empty deltas of all non-building bitmap indexes inside `capture_checkpoint`
    /// (O(indexes), zero I/O, exact at `checkpoint_ts`). Returns the captured list for checkpoint
    /// segment flushing & manifest installation.
    pub(crate) fn freeze_for_checkpoint(
        &self,
        checkpoint_ts: Timestamp,
        freeze_deltas: bool,
    ) -> Vec<CapturedBitmapIndex> {
        let all = self.all_indexes();
        let mut out = Vec::with_capacity(all.len());
        let mut retired = Vec::new();
        for live in all {
            let entry = {
                let mut st = engine_lock(&live.state);
                if st.dropped || st.building {
                    continue;
                }
                if freeze_deltas && !st.active.is_empty() {
                    let frozen =
                        std::mem::replace(&mut st.active, BitmapDelta::empty(live.positions.len()));
                    st.frozen.push(Arc::new(frozen));
                    // Note: total bytes unchanged by moving active -> frozen.
                    if let Some(old) = live.publish_locked(&st) {
                        retired.push(old);
                    }
                }
                let frozen_up_to: Vec<Arc<BitmapDelta>> = st
                    .frozen
                    .iter()
                    .filter(|f| f.max_ts <= checkpoint_ts)
                    .cloned()
                    .collect();
                CapturedBitmapIndex {
                    live: Arc::clone(&live),
                    frozen_up_to,
                    has_base: st.base.is_some(),
                    lower: st.lower,
                }
            };
            out.push(entry);
        }
        drop(retired);
        out
    }

    /// Caps a table's LSM GC horizon so row versions needed to replay any WAL tail above a
    /// bitmap index's durable `replay_from` are never compacted away (`ADR-0083`). Even when
    /// `active` and `frozen` are empty (e.g., updates to non-indexed columns), WAL replay above
    /// `st.replay_from` still reads pre-images at `ts - 1` when `idx.replay_from < ts <= table.replay_from`.
    /// Returns `(capped_horizon, needs_flush)`.
    pub(crate) fn cap_gc_horizon(&self, table: TableId, horizon: Timestamp) -> (Timestamp, bool) {
        let indexes = self.indexes_of_table(table);
        if indexes.is_empty() {
            return (horizon, false);
        }
        let mut capped = horizon;
        let mut needs_flush = false;
        for live in indexes {
            let st = engine_lock(&live.state);
            if st.dropped || st.building {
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
    /// in-memory deltas so dirty metadata stays bounded even between flushes.
    pub(crate) fn prune_horizon(&self, version_horizon: Timestamp) {
        for live in self.all_indexes() {
            let old = {
                let mut st = engine_lock(&live.state);
                if st.dropped || st.building {
                    continue;
                }
                let mut changed = false;
                if version_horizon > st.lower {
                    st.lower = version_horizon;
                    changed = true;
                }
                for pos in &mut st.active.positions {
                    let old_ts: Vec<Timestamp> = pos
                        .dirty_by_ts
                        .range(..=version_horizon)
                        .map(|(&ts, _)| ts)
                        .collect();
                    if !old_ts.is_empty() {
                        for ts in old_ts {
                            pos.dirty_by_ts.remove(&ts);
                        }
                        changed = true;
                    }
                }
                if changed {
                    st.active.approx_bytes = st.active.recompute_approx_bytes();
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

    /// Flushes the oldest frozen delta of `live` to a `.seg` file and installs it in the manifest.
    /// Returns `Ok(true)` if a frozen delta was flushed.
    pub(crate) fn flush_oldest_frozen(
        &self,
        live: &LiveBitmapIndex,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let Some(_io) = live.try_lock_io() else {
            return Ok(false);
        };
        let (delta, as_base, prev_lower) = {
            let st = engine_lock(&live.state);
            if st.dropped || st.building {
                return Ok(false);
            }
            let Some(oldest) = st.frozen.first().cloned() else {
                return Ok(false);
            };
            let as_base = st.base.is_none()
                && st.deltas.is_empty()
                && oldest.live_del.is_empty()
                && oldest.positions.iter().all(|p| p.del.is_empty());
            (oldest, as_base, st.lower)
        };

        // Ensure WAL durability reaches `delta.max_ts` before registering this segment in the
        // manifest so an unsynced async commit can never become durable only in the index.
        lsm_env.make_durable(delta.max_ts)?;

        let file_id = alloc_segment_file_id(manifest)?;
        let seg_ref = match flush_delta_to_segment(
            vfs,
            file_id,
            live.def.id,
            live.def.table,
            live.positions.clone(),
            &delta,
            as_base,
            prev_lower,
            version_horizon,
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = vfs.remove(&file_name(file_id, FileKind::IndexSegment));
                return Err(e);
            }
        };
        vfs.sync_dir()?;

        let expect = BitmapSegmentExpect {
            def: live.def.clone(),
            positions: live.positions.clone(),
        };
        let reader = Arc::new(BitmapSegmentReader::open(
            vfs,
            &seg_ref,
            &expect,
            Arc::clone(&self.cache),
        )?);
        let seg_lower = reader.meta().lower_ts;

        // Install atomically in the manifest.
        let edit = ManifestEdit::new(vec![EditOp::IndexSegments {
            index: live.def.id,
            edit: IndexSegmentsEdit::Flush {
                table: live.def.table,
                family: IndexSegmentFamily::Bitmap,
                segment: seg_ref,
                replay_from: seg_ref.max_ts,
            },
        }]);
        let installed = {
            let (mut c, _rank) = lock_manifest(manifest);
            if engine_lock(&live.state).dropped {
                drop(reader);
                let _ = vfs.remove(&file_name(file_id, FileKind::IndexSegment));
                return Ok(false);
            }
            match c.install_edit(&edit) {
                Ok(outcome) => {
                    self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
                    c.cleanup();
                    Ok(reader)
                }
                Err(e) => {
                    drop(reader);
                    rizzdb_log::probe::code_probe("bitmap_segments.install_edit_retire_queue");
                    c.retire_queue().retire(file_id, FileKind::IndexSegment);
                    c.cleanup();
                    Err(e)
                }
            }
        };
        let reader = installed?;

        self.track_reader(&reader);
        let old_snap = {
            let mut st = engine_lock(&live.state);
            if st.dropped {
                return Ok(false);
            }
            if !st.frozen.is_empty() && Arc::ptr_eq(&st.frozen[0], &delta) {
                st.frozen.remove(0);
            }
            if seg_ref.is_base {
                st.base = Some(reader);
            } else {
                st.deltas.push(reader);
            }
            st.replay_from = st.replay_from.max(seg_ref.max_ts);
            st.lower = st.lower.max(seg_lower);
            let new_bytes = st.current_delta_bytes();
            let old_bytes = st.accounted_bytes;
            st.accounted_bytes = new_bytes;
            self.adjust_bytes(old_bytes, new_bytes);
            live.publish_locked(&st)
        };
        drop(old_snap);
        Ok(true)
    }

    /// Runs one `ADR-0083` merge step for `live` when `plan_merge` requests a delta or base merge.
    /// Returns `Ok(true)` if a merge was installed.
    pub(crate) fn merge_if_needed(
        &self,
        live: &LiveBitmapIndex,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        _lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let Some(_io) = live.try_lock_io() else {
            return Ok(false);
        };
        let (plan, base_reader, delta_readers) = {
            let st = engine_lock(&live.state);
            if st.dropped || st.building {
                return Ok(false);
            }
            let base_ref = st.base.as_ref().map(|b| b.segment_ref());
            let delta_refs: Vec<IndexSegmentRef> =
                st.deltas.iter().map(|d| d.segment_ref()).collect();
            let Some(plan) = plan_merge(base_ref.as_ref(), &delta_refs) else {
                return Ok(false);
            };
            (plan, st.base.clone(), st.deltas.clone())
        };

        let as_base = plan == MergePlan::BaseMerge;
        let merge_base = if as_base {
            base_reader.as_deref()
        } else {
            None
        };
        let mut removed_ids: Vec<FileId> = Vec::with_capacity(1 + delta_readers.len());
        if let Some(b) = merge_base {
            removed_ids.push(b.file_ref().id);
        }
        for d in &delta_readers {
            removed_ids.push(d.file_ref().id);
        }

        let file_id = alloc_segment_file_id(manifest)?;
        let (seg_ref, new_lower) = match merge_bitmap_segments(
            vfs,
            file_id,
            live.def.id,
            live.def.table,
            live.positions.clone(),
            merge_base,
            &delta_readers,
            as_base,
            version_horizon,
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = vfs.remove(&file_name(file_id, FileKind::IndexSegment));
                return Err(e);
            }
        };
        vfs.sync_dir()?;

        let expect = BitmapSegmentExpect {
            def: live.def.clone(),
            positions: live.positions.clone(),
        };
        let reader = Arc::new(BitmapSegmentReader::open(
            vfs,
            &seg_ref,
            &expect,
            Arc::clone(&self.cache),
        )?);

        let edit = ManifestEdit::new(vec![EditOp::IndexSegments {
            index: live.def.id,
            edit: IndexSegmentsEdit::Merge {
                removed: removed_ids.clone(),
                added: seg_ref,
            },
        }]);
        let installed = {
            let (mut c, _rank) = lock_manifest(manifest);
            if engine_lock(&live.state).dropped {
                drop(reader);
                let _ = vfs.remove(&file_name(file_id, FileKind::IndexSegment));
                return Ok(false);
            }
            match c.install_edit(&edit) {
                Ok(outcome) => {
                    self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
                    c.cleanup();
                    Ok(reader)
                }
                Err(e) => {
                    drop(reader);
                    rizzdb_log::probe::code_probe("bitmap_segments.install_edit_retire_queue");
                    c.retire_queue().retire(file_id, FileKind::IndexSegment);
                    c.cleanup();
                    Err(e)
                }
            }
        };
        let reader = installed?;

        self.track_reader(&reader);
        let old_snap = {
            let mut st = engine_lock(&live.state);
            if st.dropped {
                return Ok(false);
            }
            if as_base {
                st.base = Some(reader);
                st.deltas
                    .retain(|d| !removed_ids.contains(&d.file_ref().id));
            } else {
                st.deltas
                    .retain(|d| !removed_ids.contains(&d.file_ref().id));
                st.deltas.push(reader);
                st.deltas.sort_by_key(|d| d.meta().min_ts);
            }
            st.lower = st.lower.max(new_lower);
            live.publish_locked(&st)
        };
        drop(base_reader);
        drop(delta_readers);
        drop(old_snap);
        // Any replaced readers with no concurrent snapshot holders have now queued themselves
        // into `RetireQueue` after closing their handles; sweep them right away.
        lock_manifest(manifest).0.cleanup();
        Ok(true)
    }

    /// Raises `replay_from` to `version_horizon` (or freezes a non-empty active delta blocking GC)
    /// when a bitmap index lags behind `version_horizon` so LSM compaction is never pinned
    /// indefinitely (`ADR-0083`).
    fn unblock_gc_horizon(
        &self,
        live: &LiveBitmapIndex,
        manifest: &EngineMutex<Checkpointer>,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let Some(_io) = live.try_lock_io() else {
            return Ok(false);
        };
        enum Action {
            None,
            RaiseTo(Timestamp),
        }
        let action = {
            let mut st = engine_lock(&live.state);
            if st.dropped || st.building || st.replay_from >= version_horizon {
                Action::None
            } else if !st.active.is_empty() {
                if st.active.max_ts <= version_horizon {
                    let frozen =
                        std::mem::replace(&mut st.active, BitmapDelta::empty(live.positions.len()));
                    st.frozen.push(Arc::new(frozen));
                    let old = live.publish_locked(&st);
                    drop(st);
                    drop(old);
                    return Ok(true);
                }
                Action::None
            } else if st.frozen.is_empty() {
                Action::RaiseTo(version_horizon)
            } else {
                Action::None
            }
        };
        match action {
            Action::None => Ok(false),
            Action::RaiseTo(target) => {
                lsm_env.make_durable(target)?;
                let raised = {
                    let (mut c, _rank) = lock_manifest(manifest);
                    let st = engine_lock(&live.state);
                    if st.dropped
                        || st.building
                        || !st.frozen.is_empty()
                        || !st.active.is_empty()
                        || st.replay_from >= target
                    {
                        false
                    } else if let Some(entry) = c.current().index_segments.get(&live.def.id) {
                        if entry.replay_from >= target {
                            drop(st);
                            let mut st = engine_lock(&live.state);
                            if !st.dropped {
                                st.replay_from = st.replay_from.max(entry.replay_from);
                            }
                            false
                        } else {
                            drop(st);
                            let edit = ManifestEdit::new(vec![EditOp::IndexSegments {
                                index: live.def.id,
                                edit: IndexSegmentsEdit::RaiseReplayFrom {
                                    replay_from: target,
                                },
                            }]);
                            let outcome = c.install_edit(&edit)?;
                            self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
                            c.cleanup();
                            true
                        }
                    } else {
                        false
                    }
                };
                if raised {
                    let mut st = engine_lock(&live.state);
                    if !st.dropped {
                        st.replay_from = st.replay_from.max(target);
                    }
                }
                Ok(raised)
            }
        }
    }

    /// Runs one maintenance pass for a single bitmap index: unblocks GC horizons, flushes frozen
    /// deltas, and merges segments when `plan_merge` triggers.
    pub(crate) fn maintain_one(
        &self,
        live: &LiveBitmapIndex,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let mut did_work = false;
        if self.unblock_gc_horizon(live, manifest, lsm_env, version_horizon)? {
            did_work = true;
        }
        while self.flush_oldest_frozen(live, vfs, manifest, lsm_env, version_horizon)? {
            did_work = true;
        }
        if self.merge_if_needed(live, vfs, manifest, lsm_env, version_horizon)? {
            did_work = true;
        }
        Ok(did_work)
    }

    /// Runs background maintenance across all live bitmap indexes: unblocks GC horizons, flushes
    /// frozen deltas, and merges segments when `plan_merge` triggers.
    pub(crate) fn maintain_step(
        &self,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let mut did_work = false;
        for live in self.all_indexes() {
            if self.maintain_one(&live, vfs, manifest, lsm_env, version_horizon)? {
                did_work = true;
            }
        }
        Ok(did_work)
    }

    /// Builds the initial base `.seg` file for `CREATE BITMAP INDEX` (or recovery fallback) by
    /// streaming projected bitmap columns from `reader.scan(at_ts)` in bounded chunks of
    /// `work_batch` rows and `max_delta_bytes`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_base_segment(
        &self,
        def: &IndexDef,
        table_def: &TableDef,
        reader: &dyn TableReader,
        at_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        work_batch: usize,
    ) -> Result<Option<Arc<BitmapSegmentReader>>> {
        build_base_segment_with_cache(
            def,
            table_def,
            reader,
            at_ts,
            vfs,
            manifest,
            &self.cache,
            self.max_delta_bytes,
            work_batch,
        )
    }
}

/// Builds a base bitmap `.seg` file by streaming projected bitmap columns from `reader.scan(at_ts)`
/// in bounded chunks of `work_batch` rows and `max_delta_bytes`, opening the resulting base reader
/// against `cache`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_base_segment_with_cache(
    def: &IndexDef,
    table_def: &TableDef,
    reader: &dyn TableReader,
    at_ts: Timestamp,
    vfs: &dyn Vfs,
    manifest: &EngineMutex<Checkpointer>,
    cache: &Arc<dyn SegmentCache>,
    max_delta_bytes: u64,
    work_batch: usize,
) -> Result<Option<Arc<BitmapSegmentReader>>> {
    let work_batch = work_batch.max(1);
    let positions = PositionHeader::positions_of(def, table_def);
    let expect = BitmapSegmentExpect {
        def: def.clone(),
        positions: positions.clone(),
    };
    let proj_cols: Vec<ColumnId> = def.bitmap_positions().iter().map(|p| p.column).collect();
    let mut delta = BitmapDelta::empty(positions.len());
    let mut temp_segs: Vec<(IndexSegmentRef, Arc<BitmapSegmentReader>)> = Vec::new();
    let mut batch_changes: Vec<BitmapRowChange> = Vec::with_capacity(work_batch.min(4096));
    let mut any_row = false;

    let flush_chunk = |delta: &mut BitmapDelta,
                       temp_segs: &mut Vec<(IndexSegmentRef, Arc<BitmapSegmentReader>)>|
     -> Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        let fid = alloc_segment_file_id(manifest)?;
        let seg_ref = flush_delta_to_segment(
            vfs,
            fid,
            def.id,
            def.table,
            positions.clone(),
            delta,
            false,
            at_ts,
            at_ts,
        )?;
        let r = Arc::new(BitmapSegmentReader::open_uncached(vfs, &seg_ref, &expect)?);
        temp_segs.push((seg_ref, r));
        *delta = BitmapDelta::empty(positions.len());
        Ok(())
    };

    let mut cursor = reader.scan(
        at_ts,
        crate::table::ScanRequest::columns(RowIdRange::all(), table_def, &proj_cols, &[]),
    )?;
    loop {
        let chunk = match cursor.next_chunk(work_batch) {
            Ok(c) => c,
            Err(e) => {
                cleanup_temp_segs(vfs, &mut temp_segs);
                return Err(e);
            }
        };
        let batch = chunk.fetched.into_batch().expect("a projected scan");
        if !batch.row_ids.is_empty() {
            any_row = true;
            batch_changes.clear();
            for (j, &rid) in batch.row_ids.iter().enumerate() {
                let codes: Vec<Value> = def
                    .bitmap_positions()
                    .iter()
                    .enumerate()
                    .map(|(p_idx, p)| p.code_of(&batch.columns[p_idx].get(j)))
                    .collect();
                batch_changes.push(BitmapRowChange {
                    row_seq: rid.sequence,
                    old_codes: None,
                    new_codes: Some(codes),
                });
            }
            delta.apply_batch(at_ts, &batch_changes);
            if delta.approx_bytes() >= max_delta_bytes
                && let Err(e) = flush_chunk(&mut delta, &mut temp_segs)
            {
                cleanup_temp_segs(vfs, &mut temp_segs);
                return Err(e);
            }
        }
        if !chunk.more {
            break;
        }
    }
    if !any_row {
        return Ok(None);
    }

    let base_ref = if temp_segs.is_empty() {
        let fid = alloc_segment_file_id(manifest)?;
        match flush_delta_to_segment(
            vfs,
            fid,
            def.id,
            def.table,
            positions.clone(),
            &delta,
            true,
            at_ts,
            at_ts,
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                return Err(e);
            }
        }
    } else {
        if let Err(e) = flush_chunk(&mut delta, &mut temp_segs) {
            cleanup_temp_segs(vfs, &mut temp_segs);
            return Err(e);
        }
        let readers: Vec<Arc<BitmapSegmentReader>> =
            temp_segs.iter().map(|(_, r)| Arc::clone(r)).collect();
        let fid = alloc_segment_file_id(manifest)?;
        let merged = merge_bitmap_segments(
            vfs,
            fid,
            def.id,
            def.table,
            positions.clone(),
            None,
            &readers,
            true,
            at_ts,
        );
        drop(readers);
        cleanup_temp_segs(vfs, &mut temp_segs);
        match merged {
            Ok((r, _)) => r,
            Err(e) => {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                return Err(e);
            }
        }
    };

    vfs.sync_dir()?;
    let base_reader = Arc::new(BitmapSegmentReader::open(
        vfs,
        &base_ref,
        &expect,
        Arc::clone(cache),
    )?);
    Ok(Some(base_reader))
}

impl BitmapSegmentStore {
    /// Installs `EditOp::IndexSegments::Set` in the manifest for a newly created bitmap index
    /// (serialized under `live.io_lock` and checking `!st.dropped` so a concurrent `DROP INDEX`
    /// never gets resurrected and a newly written base `.seg` is cleaned up if dropped).
    /// Returns `Ok(true)` if installed, `Ok(false)` if the index was already dropped.
    pub(crate) fn install_created_manifest(
        &self,
        live: &LiveBitmapIndex,
        base: Option<IndexSegmentRef>,
        at_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        lsm_env: &LsmEnv,
    ) -> Result<bool> {
        lsm_env.make_durable(at_ts)?;
        let _io = live.lock_io();
        let entry = IndexSegmentsEntry {
            index: live.def.id,
            table: live.def.table,
            family: IndexSegmentFamily::Bitmap,
            replay_from: at_ts,
            base,
            deltas: Vec::new(),
        };
        let edit = ManifestEdit::new(vec![EditOp::IndexSegments {
            index: live.def.id,
            edit: IndexSegmentsEdit::Set(entry),
        }]);
        let (mut c, _rank) = lock_manifest(manifest);
        if engine_lock(&live.state).dropped {
            if let Some(b) = base {
                let _ = vfs.remove(&file_name(b.file.id, FileKind::IndexSegment));
            }
            return Ok(false);
        }
        // Guard against overwriting an entry that a concurrent flush already installed.
        if base.is_none() && c.current().index_segments.contains_key(&live.def.id) {
            return Ok(true);
        }
        let outcome = c.install_edit(&edit)?;
        self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
        c.cleanup();
        Ok(true)
    }
}

/// Snapshot of one bitmap index captured inside `capture_checkpoint` (`O(1)`).
pub(crate) struct CapturedBitmapIndex {
    pub(crate) live: Arc<LiveBitmapIndex>,
    pub(crate) frozen_up_to: Vec<Arc<BitmapDelta>>,
    pub(crate) has_base: bool,
    pub(crate) lower: Timestamp,
}

/// Result of writing checkpoint `.seg` files for one captured bitmap index (before manifest install).
pub(crate) struct StagedBitmapCheckpoint {
    pub(crate) live: Arc<LiveBitmapIndex>,
    pub(crate) flushed_frozen: Vec<(Arc<BitmapDelta>, IndexSegmentRef, Arc<BitmapSegmentReader>)>,
    pub(crate) ops: Vec<EditOp>,
}

impl CapturedBitmapIndex {
    /// Writes any frozen deltas covering `<= checkpoint_ts` to `.seg` files and builds the
    /// manifest edit ops (`Flush` or `RaiseReplayFrom` or `Set`), without installing yet.
    ///
    /// **Precondition:** the caller MUST hold `self.live.lock_io()` from before this call until
    /// after the manifest edit is installed and `commit_in_memory` completes (preventing races
    /// with background `flush_oldest_frozen` and `merge_if_needed`).
    pub(crate) fn stage_for_checkpoint(
        &self,
        checkpoint_ts: Timestamp,
        is_help: bool,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        cache: &Arc<dyn SegmentCache>,
        version_horizon: Timestamp,
    ) -> Result<StagedBitmapCheckpoint> {
        let (in_manifest, manifest_rf, manifest_has_base, manifest_has_deltas) = {
            let (c, _rank) = lock_manifest(manifest);
            match c.current().index_segments.get(&self.live.def.id) {
                Some(e) => (true, e.replay_from, e.base.is_some(), !e.deltas.is_empty()),
                None => (false, Timestamp::ZERO, false, false),
            }
        };
        // Re-read the live state under the caller-held `io_lock` so any frozen delta flushed
        // before checkpoint acquired `io_lock` is not flushed twice, and a dropped index emits
        // no ops.
        let (live_frozen, live_has_base, live_lower, dropped) = {
            let st = engine_lock(&self.live.state);
            (
                st.frozen
                    .iter()
                    .filter(|f| f.max_ts <= checkpoint_ts)
                    .cloned()
                    .collect::<Vec<_>>(),
                st.base.is_some(),
                st.lower,
                st.dropped,
            )
        };
        if dropped {
            return Ok(StagedBitmapCheckpoint {
                live: Arc::clone(&self.live),
                flushed_frozen: Vec::new(),
                ops: Vec::new(),
            });
        }

        let mut ops = Vec::new();
        let mut flushed_frozen = Vec::new();

        let _ = is_help;
        let to_flush: Vec<Arc<BitmapDelta>> = live_frozen
            .into_iter()
            .filter(|f| f.max_ts > manifest_rf && f.max_ts <= checkpoint_ts)
            .collect();

        if to_flush.is_empty() {
            if !in_manifest {
                ops.push(EditOp::IndexSegments {
                    index: self.live.def.id,
                    edit: IndexSegmentsEdit::Set(IndexSegmentsEntry {
                        index: self.live.def.id,
                        table: self.live.def.table,
                        family: IndexSegmentFamily::Bitmap,
                        replay_from: checkpoint_ts,
                        base: None,
                        deltas: Vec::new(),
                    }),
                });
            } else if manifest_rf < checkpoint_ts {
                ops.push(EditOp::IndexSegments {
                    index: self.live.def.id,
                    edit: IndexSegmentsEdit::RaiseReplayFrom {
                        replay_from: checkpoint_ts,
                    },
                });
            }
            return Ok(StagedBitmapCheckpoint {
                live: Arc::clone(&self.live),
                flushed_frozen,
                ops,
            });
        }

        let expect = BitmapSegmentExpect {
            def: self.live.def.clone(),
            positions: self.live.positions.clone(),
        };
        let mut has_base = manifest_has_base || live_has_base || self.has_base;
        let mut has_deltas = manifest_has_deltas;
        let lower = live_lower.max(self.lower);
        let last_idx = to_flush.len() - 1;

        for (i, delta) in to_flush.into_iter().enumerate() {
            let fid = alloc_segment_file_id(manifest)?;
            let as_base = !has_base
                && !has_deltas
                && delta.live_del.is_empty()
                && delta.positions.iter().all(|p| p.del.is_empty());
            let seg_ref = flush_delta_to_segment(
                vfs,
                fid,
                self.live.def.id,
                self.live.def.table,
                self.live.positions.clone(),
                &delta,
                as_base,
                lower,
                version_horizon,
            )?;
            let reader = Arc::new(BitmapSegmentReader::open(
                vfs,
                &seg_ref,
                &expect,
                Arc::clone(cache),
            )?);
            if seg_ref.is_base {
                has_base = true;
            } else {
                has_deltas = true;
            }
            let rf = if i == last_idx {
                checkpoint_ts.max(seg_ref.max_ts)
            } else {
                seg_ref.max_ts
            };
            ops.push(EditOp::IndexSegments {
                index: self.live.def.id,
                edit: IndexSegmentsEdit::Flush {
                    table: self.live.def.table,
                    family: IndexSegmentFamily::Bitmap,
                    segment: seg_ref,
                    replay_from: rf,
                },
            });
            flushed_frozen.push((delta, seg_ref, reader));
        }

        Ok(StagedBitmapCheckpoint {
            live: Arc::clone(&self.live),
            flushed_frozen,
            ops,
        })
    }
}

impl StagedBitmapCheckpoint {
    /// Commits staged checkpoint segment readers into memory after the manifest install succeeds.
    pub(crate) fn commit_in_memory(self, store: &BitmapSegmentStore, checkpoint_ts: Timestamp) {
        for (_, _, reader) in &self.flushed_frozen {
            store.track_reader(reader);
        }
        let old_snap = {
            let mut st = engine_lock(&self.live.state);
            if st.dropped {
                return;
            }
            for (delta, seg_ref, reader) in self.flushed_frozen {
                let seg_lower = reader.meta().lower_ts;
                if let Some(pos) = st.frozen.iter().position(|f| Arc::ptr_eq(f, &delta)) {
                    st.frozen.remove(pos);
                }
                if seg_ref.is_base {
                    st.base = Some(reader);
                } else {
                    st.deltas.push(reader);
                }
                st.lower = st.lower.max(seg_lower);
            }
            st.replay_from = st.replay_from.max(checkpoint_ts);
            let new_bytes = st.current_delta_bytes();
            let old_bytes = st.accounted_bytes;
            st.accounted_bytes = new_bytes;
            store.adjust_bytes(old_bytes, new_bytes);
            self.live.publish_locked(&st)
        };
        drop(old_snap);
    }

    /// Cleans up newly written `.seg` files if the checkpoint manifest install failed.
    pub(crate) fn abort_files(self, vfs: &dyn Vfs) {
        for (_, seg_ref, reader) in self.flushed_frozen {
            drop(reader);
            let _ = vfs.remove(&file_name(seg_ref.file.id, FileKind::IndexSegment));
        }
    }
}

/// A recovered segmented bitmap index handed from `recovery::open` to `EngineInner::from_parts`.
pub(crate) struct RecoveredBitmapLive {
    pub(crate) def: IndexDef,
    pub(crate) positions: Vec<PositionHeader>,
    pub(crate) base: Option<Arc<BitmapSegmentReader>>,
    pub(crate) deltas: Vec<Arc<BitmapSegmentReader>>,
    pub(crate) active: BitmapDelta,
    pub(crate) replay_from: Timestamp,
    pub(crate) lower: Timestamp,
    pub(crate) upper: Timestamp,
}

impl BitmapSegmentStore {
    /// Registers all segmented bitmap indexes recovered by `recovery::open`.
    pub(crate) fn install_recovered(&self, recovered: Vec<RecoveredBitmapLive>) {
        for r in recovered {
            self.register_live(
                r.def,
                r.positions,
                r.base,
                r.deltas,
                r.active,
                r.replay_from,
                r.lower,
                r.upper,
            );
        }
    }

    /// Clean-shutdown flush: freezes and flushes any non-empty bitmap deltas into `.seg` files
    /// and installs one manifest edit advancing `replay_from` to `close_ts`.
    pub(crate) fn flush_all_for_close(
        &self,
        close_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        version_horizon: Timestamp,
    ) -> Result<()> {
        let captured = self.freeze_for_checkpoint(close_ts, true);
        if captured.is_empty() {
            return Ok(());
        }
        let _io_guards: Vec<_> = captured.iter().map(|b| b.live.lock_io()).collect();
        let mut staged = Vec::new();
        let mut ops = Vec::new();
        let mut any_file = false;
        for b in &captured {
            if b.frozen_up_to.is_empty() {
                continue;
            }
            match b.stage_for_checkpoint(
                close_ts,
                false,
                vfs,
                manifest,
                &self.cache,
                version_horizon,
            ) {
                Ok(s) => {
                    if !s.flushed_frozen.is_empty() {
                        any_file = true;
                    }
                    ops.extend(s.ops.iter().cloned());
                    staged.push(s);
                }
                Err(e) => {
                    for s in staged {
                        s.abort_files(vfs);
                    }
                    return Err(e);
                }
            }
        }
        if ops.is_empty() {
            return Ok(());
        }
        if any_file && let Err(e) = vfs.sync_dir() {
            for s in staged {
                s.abort_files(vfs);
            }
            return Err(e);
        }
        let mut staged = staged;
        let installed = {
            let (mut c, _rank) = lock_manifest(manifest);
            match c.install_edit(&ManifestEdit::new(ops)) {
                Ok(outcome) => {
                    self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
                    c.cleanup();
                    Ok(())
                }
                Err(e) => {
                    let mut ids = Vec::new();
                    for s in staged.drain(..) {
                        for (_, seg_ref, reader) in s.flushed_frozen {
                            drop(reader);
                            ids.push((seg_ref.file.id, FileKind::IndexSegment));
                        }
                    }
                    rizzdb_log::probe::code_probe("bitmap_segments.install_edit_retire_queue");
                    c.retire_queue().retire_all(ids);
                    c.cleanup();
                    Err(e)
                }
            }
        };
        installed?;
        for s in staged {
            s.commit_in_memory(self, close_ts);
        }
        drop(_io_guards);
        Ok(())
    }
}

/// Allocates one manifest-leased `FileId` for a new `.seg` file.
pub(crate) fn alloc_segment_file_id(manifest: &EngineMutex<Checkpointer>) -> Result<FileId> {
    let (mut c, _rank) = lock_manifest(manifest);
    c.allocate()
}

fn cleanup_temp_segs(
    vfs: &dyn Vfs,
    temp_segs: &mut Vec<(IndexSegmentRef, Arc<BitmapSegmentReader>)>,
) {
    let fids: Vec<FileId> = temp_segs
        .drain(..)
        .map(|(seg, reader)| {
            drop(reader);
            seg.file.id
        })
        .collect();
    for fid in fids {
        let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
    }
}
