//! Engine-managed segmented dynamic JSON path bitmap indexes (`ADR-0083`, `ADR-0049`).
//!
//! Replaces the resident `JsonBitmapIndex` + `jbm-*.jbm` sidecar lifecycle with:
//! - Bounded in-memory signed deltas (`JsonBitmapDelta`) tracked in `MemoryManager` (`WriteBuffer`);
//! - Immutable `.seg` files (`FileKind::IndexSegment`, `IndexSegmentFamily::JsonBitmap`) registered
//!   in `ManifestV2::index_segments`;
//! - Shared `BlockCache` reads (`BlockCacheAdapter` implementing `SegmentCache`);
//! - Wait-free O(1) snapshot capture (`RwLock<Option<Arc<JsonBitmapSnapshot>>>`) on every read;
//! - Native 64-bit `RowId` bitmaps (`Candidates`) with zero 256-path cap, zero 65,536-value cap,
//!   and zero 32 MiB resident cap;
//! - Background `TaskName::Index` delta flush & merge (`MAX_DELTA_SEGMENTS = 4`, 2% base-merge
//!   threshold), deferred file retirement (`ADR-0036`), and WAL-tail-only crash recovery.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use rizzdb_core::{
    ColumnId, DataType, Error, IndexDef, IndexId, Result, RowId, TableDef, TableId, Timestamp,
    Value, ValueRange, coerce_shredded_scalar, json_extract_scalar, json_extract_typed,
};
use rizzdb_index::pbitmap::{Candidates, DenseCandidates};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::json_bitmap::{
    JsonBitmapDelta, JsonBitmapSegmentReader, JsonBitmapSnapshot, JsonBitmapStats, JsonRowChange,
    JsonSegmentExpect, PreparedJsonKeySet, flush_json_delta_to_segment, merge_json_bitmap_segments,
};
use rizzdb_index::segment::merge::{MergePlan, plan_merge};
use rizzdb_log::checkpoint::{Checkpointer, RetireQueue};
use rizzdb_log::files::{FileId, FileKind, file_name};
use rizzdb_log::manifest::{
    EditOp, IndexSegmentFamily, IndexSegmentRef, IndexSegmentsEdit, IndexSegmentsEntry,
    ManifestEdit,
};
use rizzdb_log::{CatalogChange, CatalogRecord, Record, Vfs};
use rizzdb_sync::sync::{
    EngineCondvar, EngineMutex, EngineMutexGuard, RwLock, engine_lock, read, write,
};

use crate::authority::lock_manifest;
use crate::bitmap_segments::{DEFAULT_MAX_DELTA_BYTES, alloc_segment_file_id};
use crate::catalog::IndexEntry;
use crate::lsm::LsmEnv;
use crate::registry::{MaintenancePurpose, PinKind, SnapshotRegistry};
use crate::repr::RepId;
use crate::table::{LsmStorage, Projection, RowIdRange, TableReader};
use crate::txn::WriteOp;
use crate::{Engine, EngineInner};

/// Minimum allowed delta cap per JSON bitmap index (used under tiny memory budgets / tests).
const MIN_JSON_DELTA_BYTES: u64 = 32 * 1024;

/// Computes the per-index in-memory delta cap for JSON bitmap indexes from `LsmConfig`.
pub(crate) fn json_max_delta_bytes(memtable_bytes: u64, memory_budget: u64) -> u64 {
    let by_mem = memtable_bytes / 2;
    let by_budget = memory_budget / 8;
    by_mem
        .min(by_budget)
        .clamp(MIN_JSON_DELTA_BYTES, DEFAULT_MAX_DELTA_BYTES)
}

/// One predicate evaluated against a live [`rizzdb_core::IndexKind::JsonBitmap`] index.
#[derive(Clone, Debug)]
pub enum JsonBitmapPred<'a> {
    /// Path equals any of `values` (OR).
    Values {
        /// Dot-separated JSON path (optional leading `"$."`).
        path: &'a str,
        /// Candidate scalar values.
        values: &'a [Value],
    },
    /// Path interpreted as `target_type` falls within `range`.
    Range {
        /// Dot-separated JSON path (optional leading `"$."`).
        path: &'a str,
        /// Target SQL scalar type (`Text`, `Int64`, `Float64`, `Bool`).
        target_type: DataType,
        /// Inclusive/exclusive range bounds.
        range: &'a ValueRange,
    },
}

/// Result of [`crate::Txn::json_bitmap_facet_counts`] (`ADR-0049`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JsonFacetResult {
    /// Rows matching all base, range, and selection conditions.
    pub matched: usize,
    /// Per counted JSON path: `(value, count)` pairs in sorted `Value` order, excluding zeros.
    pub columns: Vec<Vec<(Value, usize)>>,
    /// Number of committed rows fetched from storage for MVCC/overflow rechecks.
    pub rows_fetched: usize,
}

/// Prepared signed JSON bitmap changes for one transaction, computed outside the commit lock.
#[derive(Clone, Debug, Default)]
pub(crate) struct PreparedJsonCommit {
    /// Set of JSON bitmap index IDs observed on the written tables when preparation ran.
    pub(crate) prepared_indexes: BTreeSet<IndexId>,
    /// Per-index row changes (`old` -> `new` key sets).
    pub(crate) by_index: Vec<(IndexId, Vec<JsonRowChange>)>,
    /// Compact deltas built chunk-by-chunk for spilled/chunked commits.
    pub(crate) prebuilt_deltas: Vec<(IndexId, JsonBitmapDelta)>,
}

impl PreparedJsonCommit {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.by_index.is_empty() && self.prebuilt_deltas.is_empty()
    }
}

/// Mutable state of one live JSON bitmap index under its leaf mutex (never held across VFS I/O).
struct JsonBitmapIndexState {
    base: Option<Arc<JsonBitmapSegmentReader>>,
    deltas: Vec<Arc<JsonBitmapSegmentReader>>,
    frozen: Vec<Arc<JsonBitmapDelta>>,
    active: JsonBitmapDelta,
    /// Highest timestamp durably covered by `base + deltas` in the manifest.
    replay_from: Timestamp,
    /// Minimum MVCC snapshot timestamp covered by this index.
    lower: Timestamp,
    /// Last commit timestamp applied to this index (or creation timestamp).
    upper: Timestamp,
    /// `true` while initial `CREATE JSON BITMAP INDEX` backfill is still running (or failed).
    building: bool,
    /// `true` after `DROP INDEX` / `DROP TABLE`.
    dropped: bool,
    /// Resident delta bytes (`active + frozen`) last accounted into the store's `MemorySlot`.
    accounted_bytes: u64,
}

impl JsonBitmapIndexState {
    fn current_delta_bytes(&self) -> u64 {
        let frozen_b: u64 = self.frozen.iter().map(|f| f.approx_bytes()).sum();
        self.active.approx_bytes().saturating_add(frozen_b)
    }

    fn snapshot(&self, def: &IndexDef, column: ColumnId) -> JsonBitmapSnapshot {
        JsonBitmapSnapshot {
            index: def.id,
            table: def.table,
            column,
            base: self.base.clone(),
            deltas: self.deltas.clone(),
            frozen: self.frozen.clone(),
            active: self.active.clone(),
            lower: self.lower,
            upper: self.upper,
        }
    }
}

/// Live handle for one segmented JSON path bitmap index (`ADR-0083`).
pub(crate) struct LiveJsonBitmap {
    pub(crate) def: IndexDef,
    pub(crate) column: ColumnId,
    /// Shared published snapshot for concurrent readers (`None` while `building` or `dropped`).
    published: RwLock<Option<Arc<JsonBitmapSnapshot>>>,
    /// Serializes background flush, merge, and checkpoint segment writes for this index.
    /// Lock order: `io_lock` (ascending `IndexId`) -> `manifest` -> `state`. Never takes `COMMIT`.
    io_lock: EngineMutex<()>,
    /// Leaf state mutex (in-memory only, never held across VFS I/O or manifest locks).
    state: EngineMutex<JsonBitmapIndexState>,
    /// Notified when `building` transitions to `false` or `dropped` to `true`.
    ready_cv: EngineCondvar,
}

impl LiveJsonBitmap {
    fn new(def: IndexDef, column: ColumnId, state: JsonBitmapIndexState) -> Self {
        let initial_pub = if state.building || state.dropped {
            None
        } else {
            Some(Arc::new(state.snapshot(&def, column)))
        };
        Self {
            def,
            column,
            published: RwLock::new(initial_pub),
            io_lock: EngineMutex::new(()),
            state: EngineMutex::new(state),
            ready_cv: EngineCondvar::new(),
        }
    }

    /// Acquires this index's I/O serialization mutex (ascending `IndexId` order, never under
    /// `CommitSection`).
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

    /// O(1) concurrent load of the latest published [`JsonBitmapSnapshot`].
    #[inline]
    pub(crate) fn load_snapshot(&self) -> Option<Arc<JsonBitmapSnapshot>> {
        read(&self.published).clone()
    }

    /// Publishes a fresh snapshot from `st`, returning any old snapshot to drop outside locks.
    fn publish_locked(&self, st: &JsonBitmapIndexState) -> Option<Arc<JsonBitmapSnapshot>> {
        let next = if st.building || st.dropped {
            None
        } else {
            Some(Arc::new(st.snapshot(&self.def, self.column)))
        };
        std::mem::replace(&mut *write(&self.published), next)
    }

    fn expect(&self, is_base: bool) -> JsonSegmentExpect {
        JsonSegmentExpect {
            index: self.def.id,
            table: self.def.table,
            column: self.column,
            is_base,
        }
    }
}

#[derive(Default)]
struct JsonRegistry {
    by_id: BTreeMap<IndexId, Arc<LiveJsonBitmap>>,
    by_table: BTreeMap<TableId, Vec<IndexId>>,
}

/// Engine-wide registry and lifecycle manager for all segmented [`rizzdb_core::IndexKind::JsonBitmap`]
/// indexes (`ADR-0083`).
pub(crate) struct JsonBitmapStore {
    registry: RwLock<JsonRegistry>,
    /// Weak references to all currently live segment readers, keyed by `FileId`, so
    /// [`Self::retire_unreferenced`] can defer deletion until active readers drop (`ADR-0036`).
    open_readers: EngineMutex<BTreeMap<FileId, Weak<JsonBitmapSegmentReader>>>,
    cache: Arc<dyn SegmentCache>,
    max_delta_bytes: u64,
    bytes_mu: EngineMutex<()>,
    mem_bytes: AtomicU64,
    memory_slot: Option<rizzdb_core::MemorySlot>,
}

impl JsonBitmapStore {
    /// Creates a new segmented JSON bitmap store sharing `cache`.
    pub(crate) fn new(cache: Arc<dyn SegmentCache>, max_delta_bytes: u64) -> Self {
        Self {
            registry: RwLock::new(JsonRegistry::default()),
            open_readers: EngineMutex::new(BTreeMap::new()),
            cache,
            max_delta_bytes: max_delta_bytes.max(MIN_JSON_DELTA_BYTES),
            bytes_mu: EngineMutex::new(()),
            mem_bytes: AtomicU64::new(0),
            memory_slot: None,
        }
    }

    /// Attaches a unified `MemoryManager` slot (`MemoryClass::IndexDelta`) tracking live delta
    /// bytes across all JSON bitmap indexes (`ADR-0088`).
    pub(crate) fn with_memory_slot(mut self, slot: rizzdb_core::MemorySlot) -> Self {
        slot.set(self.mem_bytes.load(Ordering::Relaxed));
        self.memory_slot = Some(slot);
        self
    }

    #[inline]
    pub(crate) fn cache(&self) -> Arc<dyn SegmentCache> {
        Arc::clone(&self.cache)
    }

    /// Total resident in-memory delta bytes across all live JSON bitmap indexes.
    #[inline]
    pub(crate) fn memory_bytes(&self) -> u64 {
        self.mem_bytes.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn cached_memory_bytes(&self) -> u64 {
        self.memory_bytes()
    }

    /// Registers a newly opened reader for deferred retirement tracking.
    fn track_reader(&self, reader: &Arc<JsonBitmapSegmentReader>) {
        let mut map = engine_lock(&self.open_readers);
        map.insert(reader.file_id(), Arc::downgrade(reader));
        if map.len() > 256 {
            map.retain(|_, w| w.strong_count() > 0);
        }
    }

    /// Claims deferred retirement for any unreferenced `IndexSegment` held by a live
    /// `JsonBitmapSegmentReader`, returning all unclaimed files for downstream stores or immediate
    /// retirement (`ADR-0036`).
    pub(crate) fn defer_retire_owned(
        &self,
        retire: &RetireQueue,
        unreferenced: impl IntoIterator<Item = (FileId, FileKind)>,
    ) -> Vec<(FileId, FileKind)> {
        let mut leftover = Vec::new();
        let mut map = engine_lock(&self.open_readers);
        for (fid, kind) in unreferenced {
            if kind == FileKind::IndexSegment
                && let Some(weak) = map.remove(&fid)
                && let Some(reader) = weak.upgrade()
            {
                reader.defer_retire(retire.clone());
                continue;
            }
            leftover.push((fid, kind));
        }
        leftover
    }

    /// Routes unreferenced `.seg` files from a manifest edit to `retire`, deferring deletion until
    /// the last live `Arc<JsonBitmapSegmentReader>` closes its handle (`ADR-0036`).
    pub(crate) fn retire_unreferenced(
        &self,
        retire: &RetireQueue,
        unreferenced: Vec<(FileId, FileKind)>,
    ) {
        let leftover = self.defer_retire_owned(retire, unreferenced);
        if !leftover.is_empty() {
            retire.retire_all(leftover);
        }
    }

    fn adjust_bytes(&self, old: u64, new: u64) {
        if old == new {
            return;
        }
        let _g = engine_lock(&self.bytes_mu);
        let prev = self.mem_bytes.load(Ordering::Relaxed);
        let next = prev.saturating_sub(old).saturating_add(new);
        self.mem_bytes.store(next, Ordering::Relaxed);
        if let Some(slot) = &self.memory_slot {
            slot.set(next);
        }
    }

    /// Returns `(index_id, table_id, delta_bytes)` for the live non-building JSON bitmap index
    /// holding the largest non-empty in-memory delta (`active + frozen`).
    pub(crate) fn largest_delta_index(
        &self,
        skip_locked_io: bool,
    ) -> Option<(IndexId, TableId, u64)> {
        let indexes: Vec<Arc<LiveJsonBitmap>> =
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
            let frozen = std::mem::replace(&mut st.active, JsonBitmapDelta::empty());
            st.frozen.push(Arc::new(frozen));
            live.publish_locked(&st)
        };
        drop(old);
        true
    }

    /// Looks up a live JSON bitmap index by ID.
    pub(crate) fn get(&self, id: IndexId) -> Option<Arc<LiveJsonBitmap>> {
        read(&self.registry).by_id.get(&id).cloned()
    }

    /// Returns all live JSON bitmap indexes on `table` in ascending `IndexId` order.
    pub(crate) fn indexes_of(&self, table: TableId) -> Vec<Arc<LiveJsonBitmap>> {
        let reg = read(&self.registry);
        let Some(ids) = reg.by_table.get(&table) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| reg.by_id.get(id).cloned())
            .collect()
    }

    /// Whether `table` has any live JSON bitmap index.
    pub(crate) fn has_table_indexes(&self, table: TableId) -> bool {
        read(&self.registry)
            .by_table
            .get(&table)
            .is_some_and(|v| !v.is_empty())
    }

    /// Whether any table in `tables` has a live JSON bitmap index not present in `prepared`.
    pub(crate) fn has_unprepared_indexes(
        &self,
        tables: &BTreeSet<TableId>,
        prepared: &BTreeSet<IndexId>,
    ) -> bool {
        let reg = read(&self.registry);
        for t in tables {
            if let Some(ids) = reg.by_table.get(t)
                && ids.iter().any(|id| !prepared.contains(id))
            {
                return true;
            }
        }
        false
    }

    /// Returns all live JSON bitmap indexes in ascending `IndexId` order.
    pub(crate) fn all_indexes(&self) -> Vec<Arc<LiveJsonBitmap>> {
        read(&self.registry).by_id.values().cloned().collect()
    }

    /// Registers a newly created JSON bitmap index in `building` state inside `CommitSection` so
    /// concurrent commits buffer into `active` while the base segment is built at `at_ts`.
    pub(crate) fn register_building(
        &self,
        def: IndexDef,
        column: ColumnId,
        at_ts: Timestamp,
    ) -> Arc<LiveJsonBitmap> {
        let state = JsonBitmapIndexState {
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: JsonBitmapDelta::empty(),
            replay_from: at_ts,
            lower: at_ts,
            upper: at_ts,
            building: true,
            dropped: false,
            accounted_bytes: 0,
        };
        let live = Arc::new(LiveJsonBitmap::new(def.clone(), column, state));
        let mut reg = write(&self.registry);
        reg.by_id.insert(def.id, Arc::clone(&live));
        let list = reg.by_table.entry(def.table).or_default();
        if !list.contains(&def.id) {
            list.push(def.id);
            list.sort();
        }
        live
    }

    /// Installs the initial base segment (if any) built at `at_ts` and publishes the index live.
    pub(crate) fn finish_building(
        &self,
        live: &LiveJsonBitmap,
        base: Option<Arc<JsonBitmapSegmentReader>>,
        at_ts: Timestamp,
    ) {
        if let Some(ref b) = base {
            self.track_reader(b);
        }
        let old_snap = {
            let mut st = engine_lock(&live.state);
            if st.dropped {
                return;
            }
            st.base = base;
            st.replay_from = st.replay_from.max(at_ts);
            st.lower = st.lower.max(at_ts);
            st.upper = st.upper.max(at_ts);
            st.building = false;
            live.publish_locked(&st)
        };
        drop(old_snap);
        live.ready_cv.notify_all();
    }

    /// Registers a fully recovered live JSON bitmap index.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_live(
        &self,
        def: IndexDef,
        column: ColumnId,
        base: Option<Arc<JsonBitmapSegmentReader>>,
        deltas: Vec<Arc<JsonBitmapSegmentReader>>,
        active: JsonBitmapDelta,
        replay_from: Timestamp,
        lower: Timestamp,
        upper: Timestamp,
    ) -> Arc<LiveJsonBitmap> {
        if let Some(ref b) = base {
            self.track_reader(b);
        }
        for d in &deltas {
            self.track_reader(d);
        }
        let bytes = active.approx_bytes();
        let state = JsonBitmapIndexState {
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
        let live = Arc::new(LiveJsonBitmap::new(def.clone(), column, state));
        self.adjust_bytes(0, bytes);
        let mut reg = write(&self.registry);
        reg.by_id.insert(def.id, Arc::clone(&live));
        let list = reg.by_table.entry(def.table).or_default();
        if !list.contains(&def.id) {
            list.push(def.id);
            list.sort();
        }
        live
    }

    /// Registers all segmented JSON bitmap indexes recovered by `recovery::open`.
    pub(crate) fn install_recovered(&self, recovered: Vec<RecoveredJsonBitmapLive>) {
        for r in recovered {
            self.register_live(
                r.def,
                r.column,
                r.base,
                r.deltas,
                r.active,
                r.replay_from,
                r.lower,
                r.upper,
            );
        }
    }

    /// Removes a dropped JSON bitmap index from the live registry and clears its delta bytes.
    pub(crate) fn remove(&self, id: IndexId) {
        let removed = {
            let mut reg = write(&self.registry);
            let live = reg.by_id.remove(&id);
            if let Some(ref l) = live
                && let Some(list) = reg.by_table.get_mut(&l.def.table)
            {
                list.retain(|x| *x != id);
                if list.is_empty() {
                    reg.by_table.remove(&l.def.table);
                }
            }
            live
        };
        if let Some(live) = removed {
            let old_snap = {
                let mut st = engine_lock(&live.state);
                st.dropped = true;
                let old_bytes = st.accounted_bytes;
                st.accounted_bytes = 0;
                st.active = JsonBitmapDelta::empty();
                st.frozen.clear();
                self.adjust_bytes(old_bytes, 0);
                live.publish_locked(&st)
            };
            drop(old_snap);
            live.ready_cv.notify_all();
        }
    }

    /// Syncs in-memory `replay_from` when a manifest edit (e.g., direct bulk load on another
    /// table) raises `replay_from` for an untouched JSON bitmap index.
    pub(crate) fn note_replay_from_raised(&self, id: IndexId, replay_from: Timestamp) {
        let Some(live) = self.get(id) else {
            return;
        };
        let mut st = engine_lock(&live.state);
        if !st.dropped {
            st.replay_from = st.replay_from.max(replay_from);
        }
    }

    /// Prepares signed JSON bitmap row changes (`old` pre-image -> `new` after-image) for all
    /// `writes` outside `CommitSection`.
    pub(crate) fn prepare_for_writes(
        &self,
        writes: &BTreeMap<(TableId, RowId), WriteOp>,
        read_ts: Timestamp,
        table_def: impl Fn(TableId) -> Result<Arc<TableDef>>,
        reader_of: impl Fn(TableId) -> Result<Arc<dyn TableReader>>,
    ) -> Result<PreparedJsonCommit> {
        let mut by_table: BTreeMap<TableId, Vec<(RowId, &WriteOp)>> = BTreeMap::new();
        for ((t, rid), op) in writes {
            if matches!(op, WriteOp::Cancelled) {
                continue;
            }
            by_table.entry(*t).or_default().push((*rid, op));
        }

        let mut prepared_indexes = BTreeSet::new();
        let mut by_index = Vec::new();
        for (table, ops) in by_table {
            let indexes = self.indexes_of(table);
            if indexes.is_empty() {
                continue;
            }
            for ix in &indexes {
                prepared_indexes.insert(ix.def.id);
            }
            let def = table_def(table)?;

            // Collect union of JSON columns indexed on this table and row IDs needing pre-images.
            let mut cols: Vec<ColumnId> = indexes.iter().map(|ix| ix.column).collect();
            cols.sort();
            cols.dedup();

            let mut need_old: Vec<RowId> = Vec::new();
            for &(rid, op) in &ops {
                match op {
                    WriteOp::Update(..) | WriteOp::Delete(..) => need_old.push(rid),
                    WriteOp::Patch(_, patch_cols, ..) => {
                        if patch_cols.iter().any(|c| cols.binary_search(c).is_ok()) {
                            need_old.push(rid);
                        }
                    }
                    WriteOp::Insert(_) | WriteOp::Cancelled => {}
                }
            }
            let mut old_by_row: BTreeMap<RowId, Vec<Value>> = BTreeMap::new();
            if !need_old.is_empty() {
                let reader = reader_of(table)?;
                for chunk in need_old.chunks(4_096) {
                    let batch = reader
                        .multi_get(
                            read_ts,
                            chunk,
                            Projection::Columns {
                                def: &def,
                                columns: &cols,
                            },
                            crate::table::ReadCache::Fill,
                        )?
                        .into_batch()
                        .expect("projected multi_get");
                    for (r_idx, &rid) in batch.row_ids.iter().enumerate() {
                        old_by_row
                            .insert(rid, batch.columns.iter().map(|c| c.get(r_idx)).collect());
                    }
                }
            }
            let mut prepared = PreparedJsonCommit {
                prepared_indexes,
                by_index,
                prebuilt_deltas: Vec::new(),
            };
            self.prepare_table_with_preimages(
                &indexes,
                &ops,
                &def,
                &cols,
                &old_by_row,
                &mut prepared,
            );
            prepared_indexes = prepared.prepared_indexes;
            by_index = prepared.by_index;
        }
        Ok(PreparedJsonCommit {
            prepared_indexes,
            by_index,
            prebuilt_deltas: Vec::new(),
        })
    }

    /// Prepares JSON path bitmap deltas for one table using shared pre-fetched projected
    /// pre-images from `Txn::prepare()`.
    pub(crate) fn prepare_table_with_preimages(
        &self,
        indexes: &[Arc<LiveJsonBitmap>],
        ops: &[(RowId, &WriteOp)],
        def: &TableDef,
        proj_cols: &[ColumnId],
        old_by_row: &BTreeMap<RowId, Vec<Value>>,
        prepared: &mut PreparedJsonCommit,
    ) {
        for ix in indexes {
            prepared.prepared_indexes.insert(ix.def.id);
            let col = ix.column;
            let col_idx = proj_cols.binary_search(&col).ok();
            let mut changes = Vec::with_capacity(ops.len());
            for &(rid, op) in ops {
                match op {
                    WriteOp::Insert(row) => {
                        let new_ks = PreparedJsonKeySet::from_value(row.slot(def, col));
                        changes.push(JsonRowChange {
                            row_id: rid.sequence,
                            old: None,
                            new: Some(new_ks),
                        });
                    }
                    WriteOp::Update(row, _) => {
                        let idx = col_idx.expect("json bitmap column in projection");
                        let old_val = old_by_row
                            .get(&rid)
                            .map(|vals| &vals[idx])
                            .unwrap_or(&Value::Null);
                        let new_val = row.slot(def, col);
                        if old_val == new_val {
                            continue;
                        }
                        changes.push(JsonRowChange {
                            row_id: rid.sequence,
                            old: Some(PreparedJsonKeySet::from_value(old_val)),
                            new: Some(PreparedJsonKeySet::from_value(new_val)),
                        });
                    }
                    WriteOp::Patch(row, patch_cols, ..) => {
                        if !patch_cols.contains(&col) {
                            continue;
                        }
                        let idx = col_idx.expect("json bitmap column in projection");
                        let old_val = old_by_row
                            .get(&rid)
                            .map(|vals| &vals[idx])
                            .unwrap_or(&Value::Null);
                        let new_val = row.slot(def, col);
                        if old_val == new_val {
                            continue;
                        }
                        changes.push(JsonRowChange {
                            row_id: rid.sequence,
                            old: Some(PreparedJsonKeySet::from_value(old_val)),
                            new: Some(PreparedJsonKeySet::from_value(new_val)),
                        });
                    }
                    WriteOp::Delete(..) => {
                        // Tombstone-only delete: `JsonBitmapDelta` masks deleted rows via
                        // `live_del` without parsing the superseded JSON document.
                        changes.push(JsonRowChange {
                            row_id: rid.sequence,
                            old: Some(PreparedJsonKeySet::default()),
                            new: None,
                        });
                    }
                    WriteOp::Cancelled => {}
                }
            }
            if !changes.is_empty() {
                prepared.by_index.push((ix.def.id, changes));
            }
        }
    }

    /// Applies prepared JSON bitmap changes inside `CommitSection::publish` in O(log V), freezing
    /// the active delta when it reaches `max_delta_bytes`. Returns `(retired_snapshots, needs_maint)`.
    pub(crate) fn apply_prepared(
        &self,
        commit_ts: Timestamp,
        prepared: PreparedJsonCommit,
    ) -> (Vec<Arc<JsonBitmapSnapshot>>, bool) {
        if prepared.is_empty() {
            return (Vec::new(), false);
        }
        let mut retired = Vec::new();
        let mut needs_maint = false;

        for (idx_id, changes) in prepared.by_index {
            let Some(live) = self.get(idx_id) else {
                continue;
            };
            let old_snap = {
                let mut st = engine_lock(&live.state);
                if st.dropped {
                    continue;
                }
                let applied = st.active.apply_batch(commit_ts, &changes);
                if applied > 0 {
                    st.upper = st.upper.max(commit_ts);
                    if st.active.approx_bytes() >= self.max_delta_bytes {
                        let frozen = std::mem::replace(&mut st.active, JsonBitmapDelta::empty());
                        st.frozen.push(Arc::new(frozen));
                        needs_maint = true;
                    }
                    let new_bytes = st.current_delta_bytes();
                    let old_bytes = st.accounted_bytes;
                    st.accounted_bytes = new_bytes;
                    self.adjust_bytes(old_bytes, new_bytes);
                    live.publish_locked(&st)
                } else {
                    st.upper = st.upper.max(commit_ts);
                    live.publish_locked(&st)
                }
            };
            if let Some(s) = old_snap {
                retired.push(s);
            }
        }

        for (idx_id, mut delta) in prepared.prebuilt_deltas {
            let Some(live) = self.get(idx_id) else {
                continue;
            };
            if delta.is_empty() {
                continue;
            }
            // Stamp delta with exact `commit_ts`, preserving every mutated row (including
            // `overflow_any` transitions and previously recorded dirty rows).
            delta.min_ts = commit_ts;
            delta.max_ts = commit_ts;
            let mut dirty = rizzdb_index::pbitmap::PBitmap::new();
            for (_, bm) in delta.dirty_by_ts.iter() {
                for r in bm.iter() {
                    dirty.insert(r);
                }
            }
            for r in delta.live_ins.iter() {
                dirty.insert(r);
            }
            for r in delta.live_del.iter() {
                dirty.insert(r);
            }
            for r in delta.overflow_any_add.iter() {
                dirty.insert(r);
            }
            for r in delta.overflow_any_del.iter() {
                dirty.insert(r);
            }
            for (_, bm) in delta.add.iter() {
                for r in bm.iter() {
                    dirty.insert(r);
                }
            }
            for (_, bm) in delta.del.iter() {
                for r in bm.iter() {
                    dirty.insert(r);
                }
            }
            delta.dirty_by_ts = rizzdb_index::pmap::PMap::new();
            if !dirty.is_empty() {
                delta.dirty_by_ts.insert(commit_ts, dirty);
            }
            let old_snap = {
                let mut st = engine_lock(&live.state);
                if st.dropped {
                    continue;
                }
                st.upper = st.upper.max(commit_ts);
                if st.active.approx_bytes() + delta.approx_bytes() >= self.max_delta_bytes {
                    if !st.active.is_empty() {
                        let frozen = std::mem::replace(&mut st.active, JsonBitmapDelta::empty());
                        st.frozen.push(Arc::new(frozen));
                    }
                    st.frozen.push(Arc::new(delta));
                    needs_maint = true;
                } else {
                    st.active.merge_from(&delta);
                }
                let new_bytes = st.current_delta_bytes();
                let old_bytes = st.accounted_bytes;
                st.accounted_bytes = new_bytes;
                self.adjust_bytes(old_bytes, new_bytes);
                live.publish_locked(&st)
            };
            if let Some(s) = old_snap {
                retired.push(s);
            }
        }

        (retired, needs_maint)
    }

    /// Prunes settled dirty timestamps `<= horizon` from active deltas across all live JSON
    /// bitmap indexes.
    pub(crate) fn prune_horizon(&self, horizon: Timestamp) {
        let mut retired = Vec::new();
        for live in self.all_indexes() {
            let old_snap = {
                let mut st = engine_lock(&live.state);
                if st.dropped || st.building {
                    continue;
                }
                let before = st.active.approx_bytes();
                st.active.prune_dirty_up_to(horizon);
                st.lower = st.lower.max(horizon).min(st.upper);
                if st.active.approx_bytes() != before {
                    let new_bytes = st.current_delta_bytes();
                    let old_bytes = st.accounted_bytes;
                    st.accounted_bytes = new_bytes;
                    self.adjust_bytes(old_bytes, new_bytes);
                }
                live.publish_locked(&st)
            };
            if let Some(s) = old_snap {
                retired.push(s);
            }
        }
        drop(retired);
    }

    /// Caps LSM GC `horizon` for `table` at `min(replay_from)` across all live JSON bitmap
    /// indexes on `table` so LSM compaction never drops pre-images needed for WAL tail replay
    /// (`ADR-0083`). Returns `(capped_horizon, needs_maint)`.
    pub(crate) fn cap_gc_horizon(&self, table: TableId, horizon: Timestamp) -> (Timestamp, bool) {
        let mut capped = horizon;
        let mut needs_maint = false;
        for live in self.indexes_of(table) {
            let st = engine_lock(&live.state);
            if st.dropped || st.building {
                continue;
            }
            if st.replay_from < capped {
                capped = st.replay_from;
                needs_maint = true;
            }
        }
        (capped, needs_maint)
    }

    /// Unblocks stalled LSM GC by freezing an active delta or emitting `RaiseReplayFrom` when
    /// `st.replay_from < version_horizon`.
    fn unblock_gc_horizon(
        &self,
        live: &LiveJsonBitmap,
        manifest: &EngineMutex<Checkpointer>,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        enum Action {
            None,
            Raise(Timestamp),
        }
        let action = {
            let mut st = engine_lock(&live.state);
            if st.dropped
                || st.building
                || st.replay_from >= version_horizon
                || !st.frozen.is_empty()
            {
                Action::None
            } else if !st.active.is_empty() {
                let frozen = std::mem::replace(&mut st.active, JsonBitmapDelta::empty());
                st.frozen.push(Arc::new(frozen));
                let old_snap = live.publish_locked(&st);
                drop(st);
                drop(old_snap);
                return Ok(true);
            } else {
                Action::Raise(version_horizon)
            }
        };
        match action {
            Action::None => Ok(false),
            Action::Raise(target) => {
                let Some(_io) = live.try_lock_io() else {
                    return Ok(false);
                };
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

    /// Flushes the oldest frozen in-memory delta of `live` into an immutable `.seg` file and
    /// installs a manifest `Flush` edit.
    pub(crate) fn flush_oldest_frozen(
        &self,
        live: &LiveJsonBitmap,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let Some(_io) = live.try_lock_io() else {
            return Ok(false);
        };
        let (delta, has_base, has_deltas, lower) = {
            let st = engine_lock(&live.state);
            if st.dropped || st.building || st.frozen.is_empty() {
                return Ok(false);
            }
            (
                Arc::clone(&st.frozen[0]),
                st.base.is_some(),
                !st.deltas.is_empty(),
                st.lower,
            )
        };

        // Ensure WAL durability reaches `delta.max_ts` before registering the segment in manifest.
        lsm_env.make_durable(delta.max_ts)?;

        let fid = alloc_segment_file_id(manifest)?;
        let as_base = !has_base
            && !has_deltas
            && delta.live_del.is_empty()
            && delta.overflow_any_del.is_empty()
            && delta.del.is_empty();
        let seg_ref = match flush_json_delta_to_segment(
            vfs,
            fid,
            live.def.id,
            live.def.table,
            live.column,
            &delta,
            as_base,
            lower,
            version_horizon,
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                return Err(e);
            }
        };
        if let Err(e) = vfs.sync_dir() {
            let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
            return Err(e);
        }

        let reader = match JsonBitmapSegmentReader::open(
            vfs,
            &seg_ref,
            &live.expect(seg_ref.is_base),
            Arc::clone(&self.cache),
        ) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                return Err(e);
            }
        };

        let installed = {
            let (mut c, _rank) = lock_manifest(manifest);
            if engine_lock(&live.state).dropped {
                drop(reader);
                let _ = vfs.remove(&file_name(seg_ref.file.id, FileKind::IndexSegment));
                return Ok(false);
            }
            let rf = seg_ref.max_ts;
            let edit = ManifestEdit::new(vec![EditOp::IndexSegments {
                index: live.def.id,
                edit: IndexSegmentsEdit::Flush {
                    table: live.def.table,
                    family: IndexSegmentFamily::JsonBitmap,
                    segment: seg_ref,
                    replay_from: rf,
                },
            }]);
            match c.install_edit(&edit) {
                Ok(outcome) => {
                    self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
                    c.cleanup();
                    Ok(reader)
                }
                Err(e) => {
                    drop(reader);
                    c.retire_queue()
                        .retire(seg_ref.file.id, FileKind::IndexSegment);
                    c.cleanup();
                    Err(e)
                }
            }
        }?;

        self.track_reader(&installed);
        let seg_lower = installed.meta().lower_ts;
        let old_snap = {
            let mut st = engine_lock(&live.state);
            if st.dropped {
                return Ok(false);
            }
            if let Some(pos) = st.frozen.iter().position(|f| Arc::ptr_eq(f, &delta)) {
                st.frozen.remove(pos);
            }
            if seg_ref.is_base {
                st.base = Some(installed);
            } else {
                st.deltas.push(installed);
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

    /// Merges JSON bitmap `.seg` files according to `ADR-0083` (`plan_merge`: at most 1 base +
    /// 4 delta segments; 2% base-merge threshold).
    pub(crate) fn merge_if_needed(
        &self,
        live: &LiveJsonBitmap,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        _lsm_env: &LsmEnv,
        version_horizon: Timestamp,
    ) -> Result<bool> {
        let Some(_io) = live.try_lock_io() else {
            return Ok(false);
        };
        let (base, deltas) = {
            let st = engine_lock(&live.state);
            if st.dropped || st.building || st.deltas.is_empty() {
                return Ok(false);
            }
            (st.base.clone(), st.deltas.clone())
        };
        let base_ref = base.as_ref().map(|b| b.segment_ref());
        let delta_refs: Vec<IndexSegmentRef> = deltas.iter().map(|d| d.segment_ref()).collect();
        let Some(plan) = plan_merge(base_ref.as_ref(), &delta_refs) else {
            return Ok(false);
        };
        let into_base = matches!(plan, MergePlan::BaseMerge);
        let replaced_ids: Vec<FileId> = if into_base {
            base.iter()
                .map(|b| b.file_id())
                .chain(deltas.iter().map(|d| d.file_id()))
                .collect()
        } else {
            deltas.iter().map(|d| d.file_id()).collect()
        };

        let fid = alloc_segment_file_id(manifest)?;
        let merged_ref = match merge_json_bitmap_segments(
            vfs,
            fid,
            live.def.id,
            live.def.table,
            live.column,
            base.as_deref(),
            &deltas,
            into_base,
            version_horizon,
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                return Err(e);
            }
        };
        if let Err(e) = vfs.sync_dir() {
            let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
            return Err(e);
        }

        let reader = match JsonBitmapSegmentReader::open(
            vfs,
            &merged_ref,
            &live.expect(merged_ref.is_base),
            Arc::clone(&self.cache),
        ) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                return Err(e);
            }
        };

        let installed = {
            let (mut c, _rank) = lock_manifest(manifest);
            if engine_lock(&live.state).dropped {
                drop(reader);
                let _ = vfs.remove(&file_name(merged_ref.file.id, FileKind::IndexSegment));
                return Ok(false);
            }
            let edit = ManifestEdit::new(vec![EditOp::IndexSegments {
                index: live.def.id,
                edit: IndexSegmentsEdit::Merge {
                    removed: replaced_ids.clone(),
                    added: merged_ref,
                },
            }]);
            match c.install_edit(&edit) {
                Ok(outcome) => {
                    self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
                    c.cleanup();
                    Ok(reader)
                }
                Err(e) => {
                    drop(reader);
                    c.retire_queue()
                        .retire(merged_ref.file.id, FileKind::IndexSegment);
                    c.cleanup();
                    Err(e)
                }
            }
        }?;

        self.track_reader(&installed);
        let seg_lower = installed.meta().lower_ts;
        let old_snap = {
            let mut st = engine_lock(&live.state);
            if st.dropped {
                return Ok(false);
            }
            let replaced_set: BTreeSet<FileId> = replaced_ids.into_iter().collect();
            if into_base {
                st.base = Some(installed);
                st.deltas.retain(|d| !replaced_set.contains(&d.file_id()));
            } else {
                let first_pos = st
                    .deltas
                    .iter()
                    .position(|d| replaced_set.contains(&d.file_id()))
                    .unwrap_or(0);
                st.deltas.retain(|d| !replaced_set.contains(&d.file_id()));
                st.deltas.insert(first_pos, installed);
            }
            st.lower = st.lower.max(seg_lower);
            live.publish_locked(&st)
        };
        drop(base);
        drop(deltas);
        drop(old_snap);
        // Replaced readers with no concurrent snapshot holders have now queued themselves into
        // `RetireQueue` after closing their handles (`ADR-0036`); sweep them immediately.
        lock_manifest(manifest).0.cleanup();
        Ok(true)
    }

    /// Runs one maintenance pass for a single JSON bitmap index.
    pub(crate) fn maintain_one(
        &self,
        live: &LiveJsonBitmap,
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

    /// Runs maintenance across all live JSON bitmap indexes (used in manual maintenance mode).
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

    /// Installs `EditOp::IndexSegments::Set` in the manifest for a newly created JSON bitmap index
    /// (serialized under `live.io_lock` and checking `!st.dropped`).
    ///
    /// On `Ok(false)` (concurrent `DROP INDEX` observed before install) or `Err(_)`, the caller is
    /// responsible for dropping any open `base_reader` handle *before* retiring/removing `base`
    /// (`ADR-0036`).
    pub(crate) fn install_created_manifest(
        &self,
        live: &LiveJsonBitmap,
        def: &IndexDef,
        base: Option<IndexSegmentRef>,
        at_ts: Timestamp,
        manifest: &EngineMutex<Checkpointer>,
        lsm_env: &LsmEnv,
    ) -> Result<bool> {
        lsm_env.make_durable(at_ts)?;
        let _io = live.lock_io();
        let entry = IndexSegmentsEntry {
            index: def.id,
            table: def.table,
            family: IndexSegmentFamily::JsonBitmap,
            replay_from: at_ts,
            base,
            deltas: Vec::new(),
        };
        let edit = ManifestEdit::new(vec![EditOp::IndexSegments {
            index: def.id,
            edit: IndexSegmentsEdit::Set(entry),
        }]);
        let (mut c, _rank) = lock_manifest(manifest);
        if engine_lock(&live.state).dropped {
            return Ok(false);
        }
        if base.is_none() && c.current().index_segments.contains_key(&def.id) {
            return Ok(true);
        }
        let outcome = c.install_edit(&edit)?;
        self.retire_unreferenced(&c.retire_queue(), outcome.unreferenced);
        c.cleanup();
        Ok(true)
    }

    /// Builds the initial base `.seg` file for `CREATE JSON BITMAP INDEX` (or recovery fallback)
    /// using either shredded LSM column groups or projected `reader.scan(at_ts)` chunks, spilling
    /// and streaming-merging if the table exceeds `max_delta_bytes`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_base_segment(
        &self,
        def: &IndexDef,
        column: ColumnId,
        table_def: &TableDef,
        reader: &dyn TableReader,
        lsm_storage: Option<&LsmStorage>,
        at_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        work_batch: usize,
    ) -> Result<Option<Arc<JsonBitmapSegmentReader>>> {
        build_json_base_segment_with_cache(
            def,
            column,
            table_def,
            reader,
            lsm_storage,
            at_ts,
            vfs,
            manifest,
            &self.cache,
            self.max_delta_bytes,
            work_batch,
        )
    }

    /// Captures and freezes active deltas for every live JSON bitmap index for checkpointing.
    pub(crate) fn freeze_for_checkpoint(
        &self,
        up_to_ts: Timestamp,
        force_active: bool,
    ) -> Vec<CapturedJsonBitmapIndex> {
        let mut out = Vec::new();
        let mut retired = Vec::new();
        for live in self.all_indexes() {
            let (cap, old_snap) = {
                let mut st = engine_lock(&live.state);
                if st.dropped || st.building {
                    continue;
                }
                let mut old_snap = None;
                if force_active && !st.active.is_empty() && st.active.max_ts <= up_to_ts {
                    let frozen = std::mem::replace(&mut st.active, JsonBitmapDelta::empty());
                    st.frozen.push(Arc::new(frozen));
                    old_snap = live.publish_locked(&st);
                }
                let frozen_up_to: Vec<Arc<JsonBitmapDelta>> = st
                    .frozen
                    .iter()
                    .filter(|f| f.max_ts <= up_to_ts)
                    .cloned()
                    .collect();
                (
                    CapturedJsonBitmapIndex {
                        live: Arc::clone(&live),
                        frozen_up_to,
                        has_base: st.base.is_some(),
                        lower: st.lower,
                    },
                    old_snap,
                )
            };
            if let Some(s) = old_snap {
                retired.push(s);
            }
            out.push(cap);
        }
        drop(retired);
        out
    }

    /// Clean-shutdown flush: freezes and flushes any non-empty JSON bitmap deltas into `.seg`
    /// files and installs one manifest edit advancing `replay_from` to `close_ts`.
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
            match b.stage_for_checkpoint(close_ts, vfs, manifest, &self.cache, version_horizon) {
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

/// Snapshot of one JSON bitmap index captured inside `capture_checkpoint` (`O(1)`).
pub(crate) struct CapturedJsonBitmapIndex {
    pub(crate) live: Arc<LiveJsonBitmap>,
    pub(crate) frozen_up_to: Vec<Arc<JsonBitmapDelta>>,
    pub(crate) has_base: bool,
    pub(crate) lower: Timestamp,
}

/// Result of writing checkpoint `.seg` files for one captured JSON bitmap index.
pub(crate) struct StagedJsonBitmapCheckpoint {
    pub(crate) live: Arc<LiveJsonBitmap>,
    pub(crate) flushed_frozen: Vec<(
        Arc<JsonBitmapDelta>,
        IndexSegmentRef,
        Arc<JsonBitmapSegmentReader>,
    )>,
    pub(crate) ops: Vec<EditOp>,
}

impl CapturedJsonBitmapIndex {
    /// Writes any frozen deltas covering `<= checkpoint_ts` to `.seg` files and builds manifest
    /// ops (`Flush` / `RaiseReplayFrom` / `Set`). Caller MUST hold `self.live.lock_io()` until
    /// after manifest install and `commit_in_memory`.
    pub(crate) fn stage_for_checkpoint(
        &self,
        checkpoint_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        cache: &Arc<dyn SegmentCache>,
        version_horizon: Timestamp,
    ) -> Result<StagedJsonBitmapCheckpoint> {
        let (in_manifest, manifest_rf, manifest_has_base, manifest_has_deltas) = {
            let (c, _rank) = lock_manifest(manifest);
            match c.current().index_segments.get(&self.live.def.id) {
                Some(e) => (true, e.replay_from, e.base.is_some(), !e.deltas.is_empty()),
                None => (false, Timestamp::ZERO, false, false),
            }
        };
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
            return Ok(StagedJsonBitmapCheckpoint {
                live: Arc::clone(&self.live),
                flushed_frozen: Vec::new(),
                ops: Vec::new(),
            });
        }

        let mut ops = Vec::new();
        let mut flushed_frozen = Vec::new();

        let to_flush: Vec<Arc<JsonBitmapDelta>> = live_frozen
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
                        family: IndexSegmentFamily::JsonBitmap,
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
            return Ok(StagedJsonBitmapCheckpoint {
                live: Arc::clone(&self.live),
                flushed_frozen,
                ops,
            });
        }

        let mut has_base = manifest_has_base || live_has_base || self.has_base;
        let mut has_deltas = manifest_has_deltas;
        let lower = live_lower.max(self.lower);
        let last_idx = to_flush.len() - 1;

        let cleanup_partial = |flushed: Vec<(
            Arc<JsonBitmapDelta>,
            IndexSegmentRef,
            Arc<JsonBitmapSegmentReader>,
        )>,
                               extra_fid: Option<FileId>| {
            for (_, sr, r) in flushed {
                drop(r);
                let _ = vfs.remove(&file_name(sr.file.id, FileKind::IndexSegment));
            }
            if let Some(fid) = extra_fid {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
            }
        };

        for (i, delta) in to_flush.into_iter().enumerate() {
            let fid = match alloc_segment_file_id(manifest) {
                Ok(fid) => fid,
                Err(e) => {
                    cleanup_partial(flushed_frozen, None);
                    return Err(e);
                }
            };
            let as_base = !has_base
                && !has_deltas
                && delta.live_del.is_empty()
                && delta.overflow_any_del.is_empty()
                && delta.del.is_empty();
            let seg_ref = match flush_json_delta_to_segment(
                vfs,
                fid,
                self.live.def.id,
                self.live.def.table,
                self.live.column,
                &delta,
                as_base,
                lower,
                version_horizon,
            ) {
                Ok(r) => r,
                Err(e) => {
                    cleanup_partial(flushed_frozen, Some(fid));
                    return Err(e);
                }
            };
            let reader = match JsonBitmapSegmentReader::open(
                vfs,
                &seg_ref,
                &self.live.expect(seg_ref.is_base),
                Arc::clone(cache),
            ) {
                Ok(r) => Arc::new(r),
                Err(e) => {
                    cleanup_partial(flushed_frozen, Some(fid));
                    return Err(e);
                }
            };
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
                    family: IndexSegmentFamily::JsonBitmap,
                    segment: seg_ref,
                    replay_from: rf,
                },
            });
            flushed_frozen.push((delta, seg_ref, reader));
        }

        Ok(StagedJsonBitmapCheckpoint {
            live: Arc::clone(&self.live),
            flushed_frozen,
            ops,
        })
    }
}

impl StagedJsonBitmapCheckpoint {
    /// Commits staged checkpoint segment readers into memory after the manifest install succeeds.
    pub(crate) fn commit_in_memory(self, store: &JsonBitmapStore, checkpoint_ts: Timestamp) {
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

/// A recovered segmented JSON bitmap index handed from `recovery::open` to `EngineInner::from_parts`.
pub(crate) struct RecoveredJsonBitmapLive {
    pub(crate) def: IndexDef,
    pub(crate) column: ColumnId,
    pub(crate) base: Option<Arc<JsonBitmapSegmentReader>>,
    pub(crate) deltas: Vec<Arc<JsonBitmapSegmentReader>>,
    pub(crate) active: JsonBitmapDelta,
    pub(crate) replay_from: Timestamp,
    pub(crate) lower: Timestamp,
    pub(crate) upper: Timestamp,
}

/// In-flight recovered segmented JSON bitmap index tracked during WAL replay in `recovery::open`.
pub(crate) struct RecoveredJsonBitmapSeg {
    pub(crate) def: IndexDef,
    pub(crate) column: ColumnId,
    pub(crate) base: Option<Arc<JsonBitmapSegmentReader>>,
    pub(crate) deltas: Vec<Arc<JsonBitmapSegmentReader>>,
    pub(crate) active: JsonBitmapDelta,
    pub(crate) spilled: Vec<(IndexSegmentRef, Arc<JsonBitmapSegmentReader>)>,
    pub(crate) replay_from: Timestamp,
    pub(crate) lower: Timestamp,
    pub(crate) bytes_read: u64,
}

/// Opens a manifest `IndexSegmentsEntry` for `IndexSegmentFamily::JsonBitmap` during recovery.
pub(crate) fn open_json_bitmap_entry(
    def: &IndexDef,
    column: ColumnId,
    entry: &IndexSegmentsEntry,
    vfs: &dyn Vfs,
    cache: &Arc<dyn SegmentCache>,
) -> Result<RecoveredJsonBitmapSeg> {
    let mut bytes_read = 0u64;
    let base = match entry.base {
        Some(b_ref) => {
            let expect = JsonSegmentExpect {
                index: def.id,
                table: def.table,
                column,
                is_base: true,
            };
            let r = Arc::new(JsonBitmapSegmentReader::open(
                vfs,
                &b_ref,
                &expect,
                Arc::clone(cache),
            )?);
            bytes_read = bytes_read.saturating_add(b_ref.file.len);
            Some(r)
        }
        None => None,
    };
    let mut deltas = Vec::with_capacity(entry.deltas.len());
    for d_ref in &entry.deltas {
        let expect = JsonSegmentExpect {
            index: def.id,
            table: def.table,
            column,
            is_base: false,
        };
        let r = Arc::new(JsonBitmapSegmentReader::open(
            vfs,
            d_ref,
            &expect,
            Arc::clone(cache),
        )?);
        bytes_read = bytes_read.saturating_add(d_ref.file.len);
        deltas.push(r);
    }
    let lower = base
        .as_ref()
        .map_or(Timestamp::ZERO, |b| b.meta().lower_ts)
        .max(
            deltas
                .iter()
                .map(|d| d.meta().lower_ts)
                .max()
                .unwrap_or(Timestamp::ZERO),
        );
    Ok(RecoveredJsonBitmapSeg {
        def: def.clone(),
        column,
        base,
        deltas,
        active: JsonBitmapDelta::empty(),
        spilled: Vec::new(),
        replay_from: entry.replay_from,
        lower,
        bytes_read,
    })
}

/// Builds a fresh base `.seg` file for a JSON bitmap index at `at_ts` (used by `CREATE JSON
/// BITMAP INDEX` and recovery fallback when a catalog index lacks a manifest entry), respecting
/// `max_delta_bytes` and `work_batch`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_json_base_segment_with_cache(
    def: &IndexDef,
    column: ColumnId,
    table_def: &TableDef,
    reader: &dyn TableReader,
    lsm_storage: Option<&LsmStorage>,
    at_ts: Timestamp,
    vfs: &dyn Vfs,
    manifest: &EngineMutex<Checkpointer>,
    cache: &Arc<dyn SegmentCache>,
    max_delta_bytes: u64,
    work_batch: usize,
) -> Result<Option<Arc<JsonBitmapSegmentReader>>> {
    let spill_cap = max_delta_bytes.max(MIN_JSON_DELTA_BYTES);
    let mut delta = JsonBitmapDelta::empty();
    let mut temp_segs: Vec<(IndexSegmentRef, Arc<JsonBitmapSegmentReader>)> = Vec::new();
    let expect_delta = JsonSegmentExpect {
        index: def.id,
        table: def.table,
        column,
        is_base: false,
    };
    let expect_base = JsonSegmentExpect {
        index: def.id,
        table: def.table,
        column,
        is_base: true,
    };

    let spill_delta = |delta: &mut JsonBitmapDelta,
                       temp_segs: &mut Vec<(IndexSegmentRef, Arc<JsonBitmapSegmentReader>)>|
     -> Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        delta.min_ts = at_ts;
        delta.max_ts = at_ts;
        let fid = alloc_segment_file_id(manifest)?;
        let seg_ref = flush_json_delta_to_segment(
            vfs, fid, def.id, def.table, column, delta, false, at_ts, at_ts,
        )?;
        let r = Arc::new(JsonBitmapSegmentReader::open_uncached(
            vfs,
            &seg_ref,
            &expect_delta,
        )?);
        temp_segs.push((seg_ref, r));
        *delta = JsonBitmapDelta::empty();
        Ok(())
    };

    let cleanup_temps = |temp_segs: Vec<(IndexSegmentRef, Arc<JsonBitmapSegmentReader>)>| {
        for (sr, r) in temp_segs {
            drop(r);
            let _ = vfs.remove(&file_name(sr.file.id, FileKind::IndexSegment));
        }
    };

    let slot = column.index();
    let used_shredded = if let Some(lsm) = lsm_storage
        && let Some(runs) = lsm.clean_column_runs_at(at_ts, &[slot])
        && let Ok(slot_u16) = u16::try_from(slot)
    {
        let mut doc_ids_u32: Vec<u32> = Vec::new();
        let mut row_ids: Vec<u64> = Vec::new();
        let mut non_null_ids: Vec<u64> = Vec::new();
        for run in &runs {
            let dir = match run.groups() {
                Ok(d) => d,
                Err(e) => {
                    cleanup_temps(temp_segs);
                    return Err(e);
                }
            };
            for (g_idx, g) in dir.as_slice().iter().enumerate() {
                if let Err(e) = crate::lsm::clean_group_doc_ids(run, g_idx, g, &mut doc_ids_u32) {
                    cleanup_temps(temp_segs);
                    return Err(e);
                }
                if doc_ids_u32.is_empty() {
                    continue;
                }
                row_ids.clear();
                row_ids.extend(doc_ids_u32.iter().map(|&d| u64::from(d)));
                delta.add_live_rows_bulk(&row_ids);
                let chunk =
                    match run.chunk_for_scan(g_idx, rizzdb_lsm::group::ChunkId::Slot(slot_u16)) {
                        Ok(c) => c,
                        Err(e) => {
                            cleanup_temps(temp_segs);
                            return Err(e);
                        }
                    };
                let vc = chunk.slot();
                if let Some((subcols, residual)) = vc.shredded_parts() {
                    let nn_ids: &[u64] = if vc.has_nulls() {
                        non_null_ids.clear();
                        for (i, &id) in row_ids.iter().enumerate() {
                            if vc.is_valid(i) {
                                non_null_ids.push(id);
                            }
                        }
                        &non_null_ids
                    } else {
                        &row_ids
                    };
                    for sc in subcols {
                        let col = match sc.chunk.decode_all_column() {
                            Ok(c) => c,
                            Err(reason) => {
                                cleanup_temps(temp_segs);
                                return Err(Error::StorageCorrupted {
                                    file: run.name().to_owned(),
                                    offset: 0,
                                    reason,
                                });
                            }
                        };
                        delta.insert_shredded_column(sc.path, &col, nn_ids);
                    }
                    if let Some(res_vc) = residual {
                        let res_col = match res_vc.decode_all_column() {
                            Ok(c) => c,
                            Err(reason) => {
                                cleanup_temps(temp_segs);
                                return Err(Error::StorageCorrupted {
                                    file: run.name().to_owned(),
                                    offset: 0,
                                    reason,
                                });
                            }
                        };
                        if let rizzdb_core::ColumnVec::Json(v) = res_col.data() {
                            for ((j_val, &valid), &id) in
                                v.iter().zip(res_col.validity().iter()).zip(nn_ids.iter())
                            {
                                if valid {
                                    delta.insert_residual_json_bulk(id, j_val);
                                }
                            }
                        }
                    }
                } else {
                    let col = match vc.decode_all_column() {
                        Ok(c) => c,
                        Err(reason) => {
                            cleanup_temps(temp_segs);
                            return Err(Error::StorageCorrupted {
                                file: run.name().to_owned(),
                                offset: 0,
                                reason,
                            });
                        }
                    };
                    if let rizzdb_core::ColumnVec::Json(v) = col.data() {
                        for ((j_val, &valid), &id) in
                            v.iter().zip(col.validity().iter()).zip(row_ids.iter())
                        {
                            if valid {
                                delta.insert_residual_json_bulk(id, j_val);
                            }
                        }
                    }
                }
                if delta.approx_bytes() >= spill_cap
                    && let Err(e) = spill_delta(&mut delta, &mut temp_segs)
                {
                    cleanup_temps(temp_segs);
                    return Err(e);
                }
            }
        }
        true
    } else {
        false
    };

    if !used_shredded {
        let cols = [column];
        let mut cursor = match reader.scan(
            at_ts,
            crate::table::ScanRequest::columns(RowIdRange::all(), table_def, &cols, &[]),
        ) {
            Ok(c) => c,
            Err(e) => {
                cleanup_temps(temp_segs);
                return Err(e);
            }
        };
        let batch_rows = work_batch.clamp(1, 4_096);
        loop {
            let chunk = match cursor.next_chunk(batch_rows) {
                Ok(c) => c,
                Err(e) => {
                    cleanup_temps(temp_segs);
                    return Err(e);
                }
            };
            let batch = chunk
                .fetched
                .into_batch()
                .expect("a projected read gives a batch");
            let col = &batch.columns[0];
            let validity = col.validity();
            match col.data() {
                rizzdb_core::ColumnVec::Json(v) => {
                    for (j, row_id) in batch.row_ids.iter().enumerate() {
                        let json = validity[j].then_some(&v[j]);
                        delta.apply_row_change(
                            at_ts,
                            &JsonRowChange {
                                row_id: row_id.sequence,
                                old: None,
                                new: Some(PreparedJsonKeySet::from_json(json)),
                            },
                        );
                    }
                }
                _ => {
                    for row_id in &batch.row_ids {
                        delta.apply_row_change(
                            at_ts,
                            &JsonRowChange {
                                row_id: row_id.sequence,
                                old: None,
                                new: Some(PreparedJsonKeySet::default()),
                            },
                        );
                    }
                }
            }
            if delta.approx_bytes() >= spill_cap
                && let Err(e) = spill_delta(&mut delta, &mut temp_segs)
            {
                cleanup_temps(temp_segs);
                return Err(e);
            }
            if !chunk.more {
                break;
            }
        }
    }

    if temp_segs.is_empty() && delta.is_empty() {
        return Ok(None);
    }

    let base_ref = if temp_segs.is_empty() {
        delta.min_ts = at_ts;
        delta.max_ts = at_ts;
        let fid = alloc_segment_file_id(manifest)?;
        match flush_json_delta_to_segment(
            vfs, fid, def.id, def.table, column, &delta, true, at_ts, at_ts,
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                return Err(e);
            }
        }
    } else {
        if let Err(e) = spill_delta(&mut delta, &mut temp_segs) {
            cleanup_temps(temp_segs);
            return Err(e);
        }
        let readers: Vec<Arc<JsonBitmapSegmentReader>> =
            temp_segs.iter().map(|(_, r)| Arc::clone(r)).collect();
        let fid = match alloc_segment_file_id(manifest) {
            Ok(fid) => fid,
            Err(e) => {
                drop(readers);
                cleanup_temps(temp_segs);
                return Err(e);
            }
        };
        let merged = merge_json_bitmap_segments(
            vfs, fid, def.id, def.table, column, None, &readers, true, at_ts,
        );
        drop(readers);
        cleanup_temps(temp_segs);
        match merged {
            Ok(r) => r,
            Err(e) => {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                return Err(e);
            }
        }
    };
    if let Err(e) = vfs.sync_dir() {
        let _ = vfs.remove(&file_name(base_ref.file.id, FileKind::IndexSegment));
        return Err(e);
    }

    let base_reader =
        match JsonBitmapSegmentReader::open(vfs, &base_ref, &expect_base, Arc::clone(cache)) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                let _ = vfs.remove(&file_name(base_ref.file.id, FileKind::IndexSegment));
                return Err(e);
            }
        };
    Ok(Some(base_reader))
}

impl EngineInner {
    /// Commits `CREATE INDEX ... USING BITMAP (json_col)`, pins `commit_ts` and registers a
    /// `building` handle *before* dropping `CommitSection`, builds the initial base `.seg` file
    /// over existing rows at `commit_ts`, registers it in `manifest.index_segments`, and spawns
    /// its background `TaskName::Index` maintenance task.
    pub(crate) fn create_json_bitmap_index_inner(
        &self,
        name: &str,
        table: TableId,
        column: ColumnId,
    ) -> Result<(IndexId, Timestamp)> {
        let mut section = self.ddl_section()?;
        let commit_ts = section.durable.meta().visible_ts.next();
        let (def, table_def, version) =
            {
                let store = section.catalog.clone();
                let latest = store.catalog.latest_catalog_version();
                let table_def = store.catalog.table_def(latest, table)?.clone();
                let id =
                    IndexId::new(u32::try_from(store.catalog.indexes.len()).map_err(|_| {
                        Error::InvalidSchema {
                            message: "too many indexes".to_owned(),
                        }
                    })?);
                let def = IndexDef::json_bitmap(id, name, table, column);
                def.validate(&table_def)?;
                if store.catalog.indexes.iter().any(|e| {
                    e.def.name == def.name && !store.catalog.index_dropped(latest, e.def.id)
                }) {
                    return Err(Error::TableExists { name: def.name });
                }
                (def, table_def, latest.next())
            };

        let create = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateIndex(def.clone()),
        });
        self.ddl_append(&mut section, &create, "create_json_bitmap_index")?;
        section.push_history(&create);
        let _poison = self.poison_on_unwind();

        let entry_def = def.clone();
        let previous = self.publish_ddl(
            &mut section,
            commit_ts,
            |next| {
                next.catalog.add_index(IndexEntry {
                    commit_ts,
                    version,
                    def: entry_def,
                });
            },
            |section| section.publish(&create, &[]),
        );
        let pin = SnapshotRegistry::pin_current(
            &self.snapshots.registry,
            &self.commit.visible_ts,
            PinKind::Maintenance(MaintenancePurpose::Build),
            &*self.config.clock,
        );
        debug_assert_eq!(pin.ts(), commit_ts, "published under CommitSection");
        let live = self
            .json_bitmaps
            .register_building(def.clone(), column, commit_ts);
        drop(section);
        drop(previous);

        // Catalog DDL is already durably committed in WAL and published at `commit_ts`;
        // on a transient backfill read error, keep the index unattached (returning `NotCovered`)
        // so reopen builds its initial base segment cleanly without failing committed DDL.
        let _ = self.finish_staged_jbm_build(&def, &table_def, column, commit_ts, &live);
        drop(pin);
        Ok((def.id, commit_ts))
    }

    /// Runs the post-section JSON-bitmap base segment build, manifest registration, publication,
    /// and maintenance task spawn for a newly registered `building` JSON-bitmap index (`ADR-0083`).
    pub(crate) fn finish_staged_jbm_build(
        &self,
        def: &IndexDef,
        table_def: &TableDef,
        column: ColumnId,
        commit_ts: Timestamp,
        live: &Arc<LiveJsonBitmap>,
    ) -> Result<()> {
        let Ok(_gate) = self.close.enter() else {
            return Ok(());
        };
        let cat = self.catalog_snapshot();
        let tbl = cat
            .tables
            .get(&def.table)
            .ok_or(Error::UnknownTable { table: def.table })?
            .clone();
        let reader = tbl.reader.clone();
        let lsm = tbl.storage();
        drop(cat);

        let base_reader = match self.json_bitmaps.build_base_segment(
            def,
            column,
            table_def,
            reader.as_ref(),
            lsm,
            commit_ts,
            self.vfs.as_ref(),
            &self.checkpoint.manifest,
            self.config.test_work_batch().max(1),
        ) {
            Ok(b) => b,
            Err(e) => {
                // Remove the unattached `building` handle so subsequent commits do not buffer
                // unboundedly in RAM; reads return `NotCovered` and reopen cleanly builds the
                // initial base segment from the catalog entry.
                self.json_bitmaps.remove(def.id);
                self.reconcile_memory_budget();
                return Err(e);
            }
        };

        let seg_ref = base_reader.as_ref().map(|r| r.segment_ref());
        match self.json_bitmaps.install_created_manifest(
            live,
            def,
            seg_ref,
            commit_ts,
            &self.checkpoint.manifest,
            &self.lsm_env,
        ) {
            Ok(true) => {
                self.json_bitmaps
                    .finish_building(live, base_reader, commit_ts);
                self.add_rep(RepId::Index(def.id));
                self.spawn_task(RepId::Index(def.id));
                if self.json_bitmaps.get(def.id).is_none() {
                    self.remove_rep(RepId::Index(def.id));
                }
                self.reconcile_memory_budget();
                Ok(())
            }
            Ok(false) => {
                drop(base_reader);
                if let Some(sr) = seg_ref {
                    let _ = self
                        .vfs
                        .remove(&file_name(sr.file.id, FileKind::IndexSegment));
                }
                self.json_bitmaps.remove(def.id);
                self.reconcile_memory_budget();
                Ok(())
            }
            Err(e) => {
                drop(base_reader);
                if let Some(sr) = seg_ref {
                    let (mut c, _rank) = lock_manifest(&self.checkpoint.manifest);
                    c.retire_queue().retire(sr.file.id, FileKind::IndexSegment);
                    c.cleanup();
                }
                self.json_bitmaps.remove(def.id);
                self.reconcile_memory_budget();
                Err(e)
            }
        }
    }
}

impl Engine {
    /// Creates an engine-managed persistent [`rizzdb_core::IndexKind::JsonBitmap`] index over a
    /// `Json` column (`ADR-0083`, `ADR-0049`).
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `TableExists`, `InvalidSchema`, `Poisoned`, or VFS I/O errors.
    pub fn create_json_bitmap_index(
        &self,
        name: &str,
        table: TableId,
        column: ColumnId,
    ) -> Result<(IndexId, Timestamp)> {
        self.inner
            .create_json_bitmap_index_inner(name, table, column)
    }

    /// Returns statistics (`doc_count`, `path_count`, `value_count`, `memory_bytes` of resident
    /// deltas) for a live dynamic JSON path bitmap index.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` / `UnknownIndex` if `index_name` is not a live JSON bitmap index.
    pub fn json_bitmap_stats(&self, index_name: &str) -> Result<JsonBitmapStats> {
        let ro = self.begin_read_only();
        let idx_id = ro.index(index_name).ok_or_else(|| Error::InvalidQuery {
            message: format!("unknown json bitmap index {index_name:?}"),
        })?;
        let live = self
            .inner
            .json_bitmaps
            .get(idx_id)
            .ok_or(Error::UnknownIndex { index: idx_id })?;
        let snap = live
            .load_snapshot()
            .ok_or(Error::UnknownIndex { index: idx_id })?;
        Ok(snap.stats())
    }
}

fn eval_json_scalar(val: &Value, path: &str) -> Option<Value> {
    let Value::Json(j) = val else {
        return None;
    };
    json_extract_scalar(j, path).ok().flatten()
}

pub(crate) fn match_json_values_row(val: &Value, path: &str, values: &[Value]) -> bool {
    let Value::Json(j) = val else {
        return false;
    };
    if let Some(sv) = eval_json_scalar(val, path) {
        return values.iter().any(|target| {
            if sv == *target {
                return true;
            }
            match target {
                Value::Float64(_) => coerce_shredded_scalar(&sv, DataType::Float64) == *target,
                Value::Text(_) => coerce_shredded_scalar(&sv, DataType::Text) == *target,
                _ => false,
            }
        });
    }
    values.iter().any(|target| {
        let Some(dt) = DataType::of_literal(target) else {
            return false;
        };
        json_extract_typed(j, path, dt).ok().as_ref() == Some(target)
    })
}

fn match_json_range_row(
    val: &Value,
    path: &str,
    target_type: DataType,
    range: &ValueRange,
) -> bool {
    let Value::Json(j) = val else {
        return false;
    };
    let Ok(extracted) = json_extract_typed(j, path, target_type) else {
        return false;
    };
    if extracted == Value::Null {
        return false;
    }
    let lo_ok = match &range.lower {
        Bound::Unbounded => true,
        Bound::Included(l) => extracted >= *l,
        Bound::Excluded(l) => extracted > *l,
    };
    if !lo_ok {
        return false;
    }
    match &range.upper {
        Bound::Unbounded => true,
        Bound::Included(u) => extracted <= *u,
        Bound::Excluded(u) => extracted < *u,
    }
}

impl crate::Txn<'_> {
    /// Collects 64-bit own-write `(row_bm, map)` entries for `(table, column)`, including any
    /// spilled write-set entries.
    fn own_json_writes(
        &self,
        table: TableId,
        column: ColumnId,
    ) -> Result<(Candidates, HashMap<u64, Option<Value>>)> {
        let mut bm = Candidates::new();
        let mut map = HashMap::new();
        let blob_reader = self.engine.blob_reader.as_ref();
        let mut record = |id: RowId, op: &WriteOp| -> Result<()> {
            bm.insert(id.sequence);
            let val = match op {
                WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                    let v = if let Some((kind, bref)) = row.blob_at(column.index()) {
                        blob_reader.read_blob(kind, bref)?
                    } else {
                        row.values()
                            .get(column.index())
                            .cloned()
                            .unwrap_or(Value::Null)
                    };
                    Some(v)
                }
                WriteOp::Delete(..) | WriteOp::Cancelled => None,
            };
            map.insert(id.sequence, val);
            Ok(())
        };
        if let Some(spilled) = &self.state.spilled
            && spilled.has_table(table)
        {
            let mut iter = spilled.merged_iter(&self.state.writes)?;
            while let Some((wt, id, op)) = iter.next_entry()? {
                if wt < table {
                    continue;
                }
                if wt > table {
                    break;
                }
                record(id, &op)?;
            }
        } else {
            for ((_, id), op) in self
                .state
                .writes
                .range((table, RowId::new(0))..)
                .take_while(|((t, _), _)| *t == table)
            {
                record(*id, op)?;
            }
        }
        Ok((bm, map))
    }

    /// Evaluates a conjunction of [`JsonBitmapPred`]s on `index` at the transaction's snapshot
    /// with uncommitted writes overlaid, returning exact matching 64-bit [`Candidates`]
    /// (`ADR-0083`, `ADR-0049`).
    ///
    /// # Errors
    ///
    /// `UnknownIndex`, `InvalidQuery`, `NotCovered`, `SnapshotTooOld`, or storage read errors.
    pub fn json_bitmap_eval(
        &self,
        index: IndexId,
        preds: &[JsonBitmapPred<'_>],
    ) -> Result<Candidates> {
        let version = self.effective_catalog_version();
        let cat = &self.catalog_view().catalog;
        let def = cat.index_def(version, index)?.clone();
        let Some(col) = def.json_bitmap_column() else {
            return Err(Error::InvalidQuery {
                message: format!("index {:?} is not a JSON bitmap index", def.name),
            });
        };
        let table = def.table;
        let read_ts = self.snapshot.read_ts;
        let staged_dropped = cat.index_dropped(version, index);
        self.guarded(Some(table), || {
            if staged_dropped || self.is_staged_index(index) {
                return Err(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                });
            }
            let live = self
                .engine
                .json_bitmaps
                .get(index)
                .ok_or(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                })?;
            let snap = live.load_snapshot().ok_or(Error::NotCovered {
                table,
                requested: read_ts,
                coverage: None,
            })?;
            if !snap.covers(read_ts) {
                return Err(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                });
            }
            let (own_bm, own_map) = self.own_json_writes(table, col)?;
            let dirty = snap.dirty_after(read_ts);

            let mut uncertain = Candidates::new();
            let mut acc: Option<Candidates> = None;
            for pred in preds {
                let (h, u) = match pred {
                    JsonBitmapPred::Values { path, values } => snap.match_values(path, values)?,
                    JsonBitmapPred::Range {
                        path,
                        target_type,
                        range,
                    } => snap.match_range(path, *target_type, range)?,
                };
                uncertain.or_assign(&u);
                acc = Some(match acc {
                    Some(prev) => prev.and(&h),
                    None => h,
                });
            }
            let mut hits = acc.unwrap_or_else(|| snap.live_rows_at_upper());

            let mut recheck = dirty;
            recheck.or_assign(&own_bm);
            recheck.or_assign(&uncertain);

            if !recheck.is_empty() {
                hits.and_not_assign(&recheck);
                let to_fetch = recheck.and_not(&own_bm);
                if !to_fetch.is_empty() {
                    let table_def = self.table_def_unguarded(table)?;
                    let authority = self.reader_of(table);
                    let mut chunk = Vec::with_capacity(4_096.min(to_fetch.len() as usize));
                    let mut iter = to_fetch.iter();
                    loop {
                        chunk.clear();
                        for seq in iter.by_ref().take(4_096) {
                            chunk.push(RowId::new(seq));
                        }
                        if chunk.is_empty() {
                            break;
                        }
                        self.check_cancel()?;
                        let batch = authority
                            .multi_get(
                                read_ts,
                                &chunk,
                                Projection::Columns {
                                    def: &table_def,
                                    columns: &[col],
                                },
                                crate::table::ReadCache::Fill,
                            )?
                            .into_batch()
                            .ok_or_else(|| Error::StorageCorrupted {
                                file: format!("table {table}"),
                                offset: 0,
                                reason: "projected multi_get did not return column batch"
                                    .to_owned(),
                            })?;
                        for (r, row_id) in batch.row_ids.iter().enumerate() {
                            let val = batch.columns[0].get(r);
                            let ok = preds.iter().all(|p| match p {
                                JsonBitmapPred::Values { path, values } => {
                                    match_json_values_row(&val, path, values)
                                }
                                JsonBitmapPred::Range {
                                    path,
                                    target_type,
                                    range,
                                } => match_json_range_row(&val, path, *target_type, range),
                            });
                            if ok {
                                hits.insert(row_id.sequence);
                            }
                        }
                    }
                }
                for (seq, opt_val) in own_map {
                    let Some(val) = opt_val else {
                        continue;
                    };
                    let ok = preds.iter().all(|p| match p {
                        JsonBitmapPred::Values { path, values } => {
                            match_json_values_row(&val, path, values)
                        }
                        JsonBitmapPred::Range {
                            path,
                            target_type,
                            range,
                        } => match_json_range_row(&val, path, *target_type, range),
                    });
                    if ok {
                        hits.insert(seq);
                    }
                }
            }

            Ok(hits)
        })
    }

    /// Computes exact disjunctive JSON path facet counts and total matched rows over `index`
    /// restricted to optional scalar `base` rows (`ADR-0083`, `ADR-0049`).
    ///
    /// # Errors
    ///
    /// `UnknownIndex`, `InvalidQuery`, `NotCovered`, `SnapshotTooOld`, or storage read errors.
    pub fn json_bitmap_facet_counts(
        &self,
        index: IndexId,
        base: Option<&Candidates>,
        base_not: Option<&Candidates>,
        ranges: &[(String, DataType, ValueRange)],
        selections: &[(String, Vec<Value>)],
        counts: &[String],
    ) -> Result<JsonFacetResult> {
        let version = self.effective_catalog_version();
        let cat = &self.catalog_view().catalog;
        let def = cat.index_def(version, index)?.clone();
        let Some(col) = def.json_bitmap_column() else {
            return Err(Error::InvalidQuery {
                message: format!("index {:?} is not a JSON bitmap index", def.name),
            });
        };
        let table = def.table;
        let read_ts = self.snapshot.read_ts;
        let staged_dropped = cat.index_dropped(version, index);
        self.guarded(Some(table), || {
            if staged_dropped || self.is_staged_index(index) {
                return Err(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                });
            }
            let live = self
                .engine
                .json_bitmaps
                .get(index)
                .ok_or(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                })?;
            let snap = live.load_snapshot().ok_or(Error::NotCovered {
                table,
                requested: read_ts,
                coverage: None,
            })?;
            if !snap.covers(read_ts) {
                return Err(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                });
            }
            let (own_bm, own_map) = self.own_json_writes(table, col)?;
            let dirty = snap.dirty_after(read_ts);

            let mut uncertain = Candidates::new();
            let mut range_bms: Vec<Candidates> = Vec::with_capacity(ranges.len());
            for (path, ty, range) in ranges {
                let (h, u) = snap.match_range(path, *ty, range)?;
                uncertain.or_assign(&u);
                range_bms.push(h);
            }
            let mut sel_bms: Vec<Candidates> = Vec::with_capacity(selections.len());
            for (path, values) in selections {
                let (h, u) = snap.match_values(path, values)?;
                uncertain.or_assign(&u);
                sel_bms.push(h);
            }

            let mut live_or_base = match base {
                Some(b) => b.and(&snap.live_rows_at_upper()),
                None => snap.live_rows_at_upper(),
            };
            if let Some(not) = base_not {
                live_or_base.and_not_assign(not);
            }

            for path in counts {
                let u = snap.path_uncertain_at_upper(path)?;
                if !u.is_empty() {
                    uncertain.or_assign(&u.and(&live_or_base));
                }
            }

            let mut recheck = dirty;
            recheck.or_assign(&own_bm);
            recheck.or_assign(&uncertain);
            if let Some(b) = base {
                recheck = recheck.and(b);
            }
            if let Some(not) = base_not {
                recheck.and_not_assign(not);
            }

            let mut clean_base = live_or_base;
            clean_base.and_not_assign(&recheck);
            for rbm in &range_bms {
                clean_base = clean_base.and(rbm);
            }

            let mut all_matched = clean_base.clone();
            for sbm in &sel_bms {
                all_matched = all_matched.and(sbm);
            }
            let mut matched = usize::try_from(all_matched.len()).unwrap_or(usize::MAX);

            let mut count_maps: Vec<BTreeMap<Value, usize>> = Vec::with_capacity(counts.len());
            for path in counts {
                let norm = path.strip_prefix("$.").unwrap_or(path);
                let mut path_base = clean_base.clone();
                for ((sel_path, _), sbm) in selections.iter().zip(&sel_bms) {
                    let sel_norm = sel_path.strip_prefix("$.").unwrap_or(sel_path);
                    if sel_norm != norm {
                        path_base = path_base.and(sbm);
                    }
                }
                let m = if path_base.is_empty() {
                    BTreeMap::new()
                } else {
                    let dense = DenseCandidates::new(&path_base);
                    snap.clean_path_counts(path, &dense)?
                };
                count_maps.push(m);
            }

            let mut rows_fetched = 0usize;
            if !recheck.is_empty() {
                let mut eval_row = |val: &Value| {
                    for (path, ty, range) in ranges {
                        if !match_json_range_row(val, path, *ty, range) {
                            return;
                        }
                    }
                    let meets: Vec<bool> = selections
                        .iter()
                        .map(|(path, vals)| match_json_values_row(val, path, vals))
                        .collect();
                    if meets.iter().all(|&m| m) {
                        matched += 1;
                    }
                    for (map, path) in count_maps.iter_mut().zip(counts) {
                        let norm = path.strip_prefix("$.").unwrap_or(path);
                        let meets_others = selections
                            .iter()
                            .zip(&meets)
                            .all(|((sp, _), &m)| m || sp.strip_prefix("$.").unwrap_or(sp) == norm);
                        if meets_others && let Some(sv) = eval_json_scalar(val, path) {
                            *map.entry(sv).or_default() += 1;
                        }
                    }
                };

                let to_fetch = recheck.and_not(&own_bm);
                if !to_fetch.is_empty() {
                    let table_def = self.table_def_unguarded(table)?;
                    let authority = self.reader_of(table);
                    let mut chunk = Vec::with_capacity(4_096.min(to_fetch.len() as usize));
                    let mut iter = to_fetch.iter();
                    loop {
                        chunk.clear();
                        for seq in iter.by_ref().take(4_096) {
                            chunk.push(RowId::new(seq));
                        }
                        if chunk.is_empty() {
                            break;
                        }
                        self.check_cancel()?;
                        let batch = authority
                            .multi_get(
                                read_ts,
                                &chunk,
                                Projection::Columns {
                                    def: &table_def,
                                    columns: &[col],
                                },
                                crate::table::ReadCache::Fill,
                            )?
                            .into_batch()
                            .expect("projected multi_get");
                        rows_fetched = rows_fetched.saturating_add(batch.row_ids.len());
                        for r in 0..batch.row_ids.len() {
                            let val = batch.columns[0].get(r);
                            eval_row(&val);
                        }
                    }
                }
                for (seq, opt_val) in own_map {
                    if !recheck.contains(seq) {
                        continue;
                    }
                    if let Some(val) = opt_val {
                        eval_row(&val);
                    }
                }
            }

            let out_cols = count_maps
                .into_iter()
                .map(|m| m.into_iter().filter(|(_, n)| *n > 0).collect())
                .collect();
            Ok(JsonFacetResult {
                matched,
                columns: out_cols,
                rows_fetched,
            })
        })
    }
}
