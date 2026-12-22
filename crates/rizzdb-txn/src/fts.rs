//! Engine-managed segmented Full-Text Search indexes (`ADR-0083`, `ADR-0046`) with native 64-bit
//! `RowId` identity throughout.
//!
//! Replaces the `u32`-limited sidecar `FtsIndex` + `fts-*.fts` lifecycle with:
//! - Bounded in-memory deltas (`FtsDelta`) with exact signed `doc_count_delta` and
//!   `total_doc_len_delta`, `deleted`/`written` 64-bit bitmaps, and timestamped `dirty_by_ts`;
//! - Immutable `.seg` files (`FileKind::IndexSegment`, `IndexSegmentFamily::Fulltext`) registered
//!   in `ManifestV2::index_segments`, with no 1 GiB file cap and no silent table-scan fallback;
//! - Shared `BlockCache` reads (`BlockCacheAdapter` implementing `SegmentCache`);
//! - Wait-free O(1) snapshot capture (`RwLock<Option<Arc<FtsSnapshot>>>`) on every query;
//! - Background `TaskName::Index` delta flush & k-way merge (`MAX_DELTA_SEGMENTS = 4`, 2%
//!   base-merge threshold), deferred file retirement (`ADR-0036`), LSM GC horizon coordination,
//!   and WAL-tail-only crash recovery.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use rizzdb_core::{
    Column, ColumnId, ColumnVec, Error, IndexDef, IndexId, IndexKind, Json, Result, Row, RowId,
    TableDef, TableId, Timestamp, Value,
};
use rizzdb_index::fts::{FtsInsertScratch, PreparedFtsDoc};
use rizzdb_index::pbitmap::Candidates;
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::fulltext::{
    FtsBulkBuilder64, FtsDelta, FtsRowChange, FtsSegmentExpect, FtsSegmentReader, FtsSnapshot,
    SortedFtsShard64, flush_fts_delta_to_segment, merge_fts_segments, write_fts_shards_to_segment,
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

/// Minimum allowed delta cap per full-text index (used under tiny memory budgets / tests).
const MIN_FTS_DELTA_BYTES: u64 = 32 * 1024;

/// Computes the per-index in-memory delta cap for full-text indexes from `LsmConfig`.
pub(crate) fn fts_max_delta_bytes(memtable_bytes: u64, memory_budget: u64) -> u64 {
    let by_mem = memtable_bytes / 2;
    let by_budget = memory_budget / 8;
    by_mem
        .min(by_budget)
        .clamp(MIN_FTS_DELTA_BYTES, DEFAULT_MAX_DELTA_BYTES)
}

/// Summary statistics for a live [`IndexKind::Fulltext`] index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FtsStats {
    /// Number of indexed live documents.
    pub doc_count: u64,
    /// Number of distinct normalized terms in the vocabulary.
    pub vocab_size: usize,
    /// Approximate heap memory footprint in bytes (delta + segment metadata directories).
    pub memory_bytes: usize,
}

/// Result of [`Engine::fts_search`]: BM25-ranked visible rows at the read snapshot.
#[derive(Clone, Debug)]
pub struct FtsHits {
    /// Total matching documents at the read snapshot (including uncommitted own writes).
    pub total_hits: u64,
    /// Whether any query token used edit-distance-1 typo fallback.
    pub used_typo_fallback: bool,
    /// Table definition at the read snapshot (for column name lookup).
    pub table_def: TableDef,
    /// Up to `limit` visible `(bm25_score, row)` pairs in descending score order.
    pub rows: Vec<(f32, Row)>,
    /// Every matching document (64-bit row sequence), exact at the read snapshot.
    pub matched: Candidates,
    /// The row of each of `rows`, in the same order.
    pub ids: Vec<RowId>,
}

/// Prepared full-text row changes for one transaction, computed outside `CommitSection`.
#[derive(Clone, Debug, Default)]
pub(crate) struct PreparedFtsCommit {
    /// Set of FTS index IDs observed on the written tables when preparation ran.
    pub(crate) prepared_indexes: BTreeSet<IndexId>,
    /// Per-index row changes (`old_doc_len` -> `new_doc`).
    pub(crate) by_index: Vec<(IndexId, Vec<FtsRowChange>)>,
    /// Compact deltas built chunk-by-chunk for spilled/chunked commits.
    pub(crate) prebuilt_deltas: Vec<(IndexId, FtsDelta)>,
}

#[inline]
fn append_nonempty_str(s: &str, out: &mut String) {
    if !s.is_empty() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(s);
    }
}

#[inline]
fn append_json_text(j: &Json, out: &mut String) {
    let _ =
        rizzdb_core::json_for_each_scalar(j, rizzdb_core::MAX_JSON_FLATTEN_DEPTH, |_path, sv| {
            if let rizzdb_core::JsonScalarRef::Text(s) = sv {
                append_nonempty_str(s, out);
            }
        });
}

/// Appends text extracted from `val` into `out` (space-separated).
pub(crate) fn append_value_text(val: &Value, out: &mut String) {
    match val {
        Value::Text(s) => append_nonempty_str(s, out),
        Value::Json(j) => append_json_text(j, out),
        _ => {}
    }
}

/// Zero-copy equivalent of [`append_value_text`] directly over a projected [`Column`] batch slot.
#[inline]
fn append_column_text(col: &Column, row: usize, out: &mut String) {
    if !col.validity()[row] {
        return;
    }
    match col.data() {
        ColumnVec::Text(v) => append_nonempty_str(&v[row], out),
        ColumnVec::Dict(d) => append_nonempty_str(d.string(d.codes[row]), out),
        ColumnVec::Json(v) => append_json_text(&v[row], out),
        _ => {}
    }
}

#[inline]
fn append_col_text(row: &Row, table_def: &TableDef, c: ColumnId, out: &mut String) {
    append_value_text(row.slot(table_def, c), out);
}

/// Extracts `(title, body)` text from `row` into reusable buffers (`columns[0]` = title,
/// `columns[1..]` = body), using [`Row::slot`] so schema-evolved `ADD COLUMN` defaults
/// materialize consistently with projected column reads.
pub(crate) fn extract_title_body_into(
    row: &Row,
    table_def: &TableDef,
    columns: &[ColumnId],
    title: &mut String,
    body: &mut String,
) {
    title.clear();
    body.clear();
    if let Some(&c) = columns.first() {
        append_col_text(row, table_def, c, title);
    }
    for &c in columns.iter().skip(1) {
        append_col_text(row, table_def, c, body);
    }
}

/// Extracts `(title, body)` text from a projected column value slice using `col_indices`.
fn extract_title_body_from_slice(
    vals: &[Value],
    col_indices: &[usize],
    title: &mut String,
    body: &mut String,
) {
    title.clear();
    body.clear();
    if let Some(&idx) = col_indices.first()
        && let Some(v) = vals.get(idx)
    {
        append_value_text(v, title);
    }
    for &idx in col_indices.iter().skip(1) {
        if let Some(v) = vals.get(idx) {
            append_value_text(v, body);
        }
    }
}

/// Deduplicates indexed column IDs into `(unique_cols, pos_to_col)`.
fn dedup_fts_columns(columns: &[ColumnId]) -> (Vec<ColumnId>, Vec<usize>) {
    let mut unique_cols: Vec<ColumnId> = Vec::with_capacity(columns.len());
    let mut pos_to_col: Vec<usize> = Vec::with_capacity(columns.len());
    for &c in columns {
        if let Some(idx) = unique_cols.iter().position(|&u| u == c) {
            pos_to_col.push(idx);
        } else {
            pos_to_col.push(unique_cols.len());
            unique_cols.push(c);
        }
    }
    (unique_cols, pos_to_col)
}

/// Mutable state of one live full-text index under its leaf mutex (never held across VFS I/O).
struct FtsIndexState {
    base: Option<Arc<FtsSegmentReader>>,
    deltas: Vec<Arc<FtsSegmentReader>>,
    frozen: Vec<Arc<FtsDelta>>,
    active: FtsDelta,
    /// Highest timestamp durably covered by `base + deltas` in the manifest.
    replay_from: Timestamp,
    /// Minimum MVCC snapshot timestamp covered by this index.
    lower: Timestamp,
    /// Latest commit timestamp applied to this index (or creation timestamp).
    upper: Timestamp,
    /// `true` while initial `CREATE FULLTEXT INDEX` base build is in progress.
    building: bool,
    /// `true` once `DROP INDEX` / `DROP TABLE` has removed this index.
    dropped: bool,
    /// Resident delta + directory bytes last accounted in `FtsStore::mem_bytes`.
    accounted_bytes: u64,
}

impl FtsIndexState {
    fn current_memory_bytes(&self) -> u64 {
        let mut b = self.active.approx_bytes();
        for f in &self.frozen {
            b = b.saturating_add(f.approx_bytes());
        }
        if let Some(base) = &self.base {
            b = b.saturating_add(base.meta().memory_bytes());
        }
        for d in &self.deltas {
            b = b.saturating_add(d.meta().memory_bytes());
        }
        b
    }

    fn current_delta_bytes(&self) -> u64 {
        let frozen_b: u64 = self.frozen.iter().map(|f| f.approx_bytes()).sum();
        self.active.approx_bytes().saturating_add(frozen_b)
    }
}

/// One live segmented full-text index handle.
pub(crate) struct LiveFts {
    pub(crate) def: IndexDef,
    pub(crate) columns: Vec<ColumnId>,
    /// Serializes segment I/O (flush, merge, checkpoint stage, create install) for this index.
    /// Lock order: acquired in ascending `IndexId` order, above `manifest`, above `state`.
    io_lock: EngineMutex<()>,
    /// Leaf mutex protecting mutable segment/delta state (never held across VFS I/O).
    state: EngineMutex<FtsIndexState>,
    /// Wait-free published snapshot (`None` while `building` or `dropped`).
    published: RwLock<Option<Arc<FtsSnapshot>>>,
    /// Signaled whenever `upper` advances (for `wait_for_index`).
    advanced: EngineCondvar,
}

impl LiveFts {
    fn new(def: IndexDef, columns: Vec<ColumnId>, state: FtsIndexState) -> Self {
        let snap = if state.building || state.dropped {
            None
        } else {
            Some(Arc::new(FtsSnapshot {
                index: def.id,
                table: def.table,
                columns: columns.clone(),
                base: state.base.clone(),
                deltas: state.deltas.clone(),
                frozen: state.frozen.clone(),
                active: state.active.clone(),
                lower: state.lower,
                upper: state.upper,
            }))
        };
        Self {
            def,
            columns,
            io_lock: EngineMutex::new(()),
            state: EngineMutex::new(state),
            published: RwLock::new(snap),
            advanced: EngineCondvar::new(),
        }
    }

    #[inline]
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

    #[inline]
    pub(crate) fn expect(&self, is_base: bool) -> FtsSegmentExpect {
        FtsSegmentExpect {
            index: self.def.id,
            table: self.def.table,
            columns: self.columns.clone(),
            is_base,
        }
    }

    /// Publishes an O(1) snapshot from `st`, returning the previous snapshot so the caller drops
    /// it outside `self.state`.
    fn publish_locked(&self, st: &FtsIndexState) -> Option<Arc<FtsSnapshot>> {
        let next = if st.building || st.dropped {
            None
        } else {
            Some(Arc::new(FtsSnapshot {
                index: self.def.id,
                table: self.def.table,
                columns: self.columns.clone(),
                base: st.base.clone(),
                deltas: st.deltas.clone(),
                frozen: st.frozen.clone(),
                active: st.active.clone(),
                lower: st.lower,
                upper: st.upper,
            }))
        };
        let prev = std::mem::replace(&mut *write(&self.published), next);
        self.advanced.notify_all();
        prev
    }

    /// Wait-free O(1) snapshot capture for queries.
    #[inline]
    pub(crate) fn snapshot(&self) -> Option<Arc<FtsSnapshot>> {
        read(&self.published).clone()
    }
}

#[derive(Default)]
struct FtsRegistry {
    by_id: BTreeMap<IndexId, Arc<LiveFts>>,
    by_table: BTreeMap<TableId, Vec<IndexId>>,
}

/// Engine-wide registry and lifecycle manager for all segmented [`IndexKind::Fulltext`] indexes
/// (`ADR-0083`, `ADR-0046`).
pub(crate) struct FtsStore {
    registry: RwLock<FtsRegistry>,
    /// Weak references to all live `FtsSegmentReader`s keyed by `FileId` for deferred retirement
    /// (`ADR-0036`).
    open_readers: EngineMutex<BTreeMap<FileId, Weak<FtsSegmentReader>>>,
    cache: Arc<dyn SegmentCache>,
    max_delta_bytes: u64,
    bytes_mu: EngineMutex<()>,
    mem_bytes: AtomicU64,
    delta_bytes: AtomicU64,
    memory_slot: Option<rizzdb_core::MemorySlot>,
}

impl FtsStore {
    /// Creates a new segmented full-text index store sharing `cache`.
    pub(crate) fn new(cache: Arc<dyn SegmentCache>, max_delta_bytes: u64) -> Self {
        Self {
            registry: RwLock::new(FtsRegistry::default()),
            open_readers: EngineMutex::new(BTreeMap::new()),
            cache,
            max_delta_bytes: max_delta_bytes.max(MIN_FTS_DELTA_BYTES),
            bytes_mu: EngineMutex::new(()),
            mem_bytes: AtomicU64::new(0),
            delta_bytes: AtomicU64::new(0),
            memory_slot: None,
        }
    }

    /// Attaches a unified `MemoryManager` slot (`MemoryClass::IndexDelta`) tracking live delta
    /// bytes (`active + frozen`) across all FTS indexes (`ADR-0088`).
    pub(crate) fn with_memory_slot(mut self, slot: rizzdb_core::MemorySlot) -> Self {
        slot.set(self.delta_bytes.load(Ordering::Relaxed));
        self.memory_slot = Some(slot);
        self
    }

    #[inline]
    pub(crate) fn cache(&self) -> Arc<dyn SegmentCache> {
        Arc::clone(&self.cache)
    }

    /// Total resident memory bytes (deltas + tiny segment directories) across all live FTS indexes.
    #[inline]
    pub(crate) fn memory_bytes(&self) -> u64 {
        self.mem_bytes.load(Ordering::Relaxed)
    }

    /// Non-delta resident segment directory metadata bytes across all live FTS indexes.
    #[inline]
    pub(crate) fn segment_metadata_bytes(&self) -> u64 {
        self.mem_bytes
            .load(Ordering::Relaxed)
            .saturating_sub(self.delta_bytes.load(Ordering::Relaxed))
    }

    #[inline]
    pub(crate) fn cached_memory_bytes(&self) -> u64 {
        self.memory_bytes()
    }

    fn track_reader(&self, reader: &Arc<FtsSegmentReader>) {
        let mut map = engine_lock(&self.open_readers);
        map.insert(reader.file_id(), Arc::downgrade(reader));
        if map.len() > 256 {
            map.retain(|_, w| w.strong_count() > 0);
        }
    }

    /// Claims deferred retirement for any unreferenced `IndexSegment` held by a live
    /// `FtsSegmentReader`, returning unclaimed files for downstream stores or immediate retirement
    /// (`ADR-0036`).
    pub(crate) fn defer_retire_owned(
        &self,
        retire: &RetireQueue,
        unreferenced: impl IntoIterator<Item = (FileId, FileKind)>,
    ) -> Vec<(FileId, FileKind)> {
        let mut leftover = Vec::new();
        let mut map = engine_lock(&self.open_readers);
        for (fid, kind) in unreferenced {
            if kind == FileKind::IndexSegment
                && let Some(weak) = map.get(&fid)
                && let Some(reader) = weak.upgrade()
            {
                reader.defer_retire(retire.clone());
                continue;
            }
            leftover.push((fid, kind));
        }
        map.retain(|_, w| w.strong_count() > 0);
        leftover
    }

    /// Routes unreferenced `.seg` files from a manifest edit to `retire`, deferring deletion until
    /// the last live `Arc<FtsSegmentReader>` closes its handle (`ADR-0036`).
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

    fn adjust_bytes(&self, old_mem: u64, new_mem: u64, old_delta: u64, new_delta: u64) {
        if old_mem == new_mem && old_delta == new_delta {
            return;
        }
        let _g = engine_lock(&self.bytes_mu);
        if old_mem != new_mem {
            let prev = self.mem_bytes.load(Ordering::Relaxed);
            let next = prev.saturating_sub(old_mem).saturating_add(new_mem);
            self.mem_bytes.store(next, Ordering::Relaxed);
        }
        if old_delta != new_delta {
            let prev = self.delta_bytes.load(Ordering::Relaxed);
            let next = prev.saturating_sub(old_delta).saturating_add(new_delta);
            self.delta_bytes.store(next, Ordering::Relaxed);
            if let Some(slot) = &self.memory_slot {
                slot.set(next);
            }
        }
    }

    /// Returns `(index_id, table_id, delta_bytes)` for the live non-building FTS index holding the
    /// largest non-empty in-memory delta (`active + frozen`).
    pub(crate) fn largest_delta_index(
        &self,
        skip_locked_io: bool,
    ) -> Option<(IndexId, TableId, u64)> {
        let indexes: Vec<Arc<LiveFts>> = read(&self.registry).by_id.values().cloned().collect();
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
            let frozen = std::mem::replace(&mut st.active, FtsDelta::empty());
            st.frozen.push(Arc::new(frozen));
            live.publish_locked(&st)
        };
        drop(old);
        true
    }

    /// Looks up a live FTS index by ID.
    pub(crate) fn get(&self, id: IndexId) -> Option<Arc<LiveFts>> {
        read(&self.registry).by_id.get(&id).cloned()
    }

    /// Returns all live FTS indexes on `table` in ascending `IndexId` order.
    pub(crate) fn indexes_of(&self, table: TableId) -> Vec<Arc<LiveFts>> {
        let reg = read(&self.registry);
        let Some(ids) = reg.by_table.get(&table) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| reg.by_id.get(id).cloned())
            .collect()
    }

    /// Whether `table` has any live FTS index.
    pub(crate) fn has_table_indexes(&self, table: TableId) -> bool {
        read(&self.registry)
            .by_table
            .get(&table)
            .is_some_and(|v| !v.is_empty())
    }

    /// Whether any table in `tables` has a live FTS index not present in `prepared`.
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

    /// Returns all live FTS indexes in ascending `IndexId` order.
    pub(crate) fn all_indexes(&self) -> Vec<Arc<LiveFts>> {
        read(&self.registry).by_id.values().cloned().collect()
    }

    /// Registers a newly created FTS index in `building` state inside `CommitSection` so
    /// concurrent commits buffer into `active` while the base segment is built at `at_ts`.
    pub(crate) fn register_building(
        &self,
        def: IndexDef,
        columns: Vec<ColumnId>,
        at_ts: Timestamp,
    ) -> Arc<LiveFts> {
        let state = FtsIndexState {
            base: None,
            deltas: Vec::new(),
            frozen: Vec::new(),
            active: FtsDelta::empty(),
            replay_from: at_ts,
            lower: at_ts,
            upper: at_ts,
            building: true,
            dropped: false,
            accounted_bytes: 0,
        };
        let live = Arc::new(LiveFts::new(def.clone(), columns, state));
        let mut reg = write(&self.registry);
        reg.by_id.insert(def.id, Arc::clone(&live));
        let vec = reg.by_table.entry(def.table).or_default();
        if !vec.contains(&def.id) {
            vec.push(def.id);
            vec.sort();
        }
        live
    }

    /// Transitions a `building` index to live once its initial base `.seg` (if any) is registered
    /// in the manifest.
    pub(crate) fn finish_building(
        &self,
        live: &LiveFts,
        base: Option<Arc<FtsSegmentReader>>,
        at_ts: Timestamp,
    ) {
        if let Some(b) = &base {
            self.track_reader(b);
        }
        let old_snap = {
            let mut st = engine_lock(&live.state);
            if st.dropped {
                return;
            }
            let old_delta = st.current_delta_bytes();
            let old_mem = st.accounted_bytes;
            st.base = base;
            st.replay_from = st.replay_from.max(at_ts);
            st.lower = st.lower.max(at_ts);
            st.upper = st.upper.max(at_ts);
            st.building = false;
            let new_mem = st.current_memory_bytes();
            let new_delta = st.current_delta_bytes();
            st.accounted_bytes = new_mem;
            self.adjust_bytes(old_mem, new_mem, old_delta, new_delta);
            live.publish_locked(&st)
        };
        drop(old_snap);
    }

    /// Installs recovered segmented FTS indexes during `Engine::open`.
    pub(crate) fn install_recovered(&self, recovered: Vec<RecoveredFtsLive>) {
        let mut reg = write(&self.registry);
        for rec in recovered {
            if let Some(b) = &rec.base {
                self.track_reader(b);
            }
            for d in &rec.deltas {
                self.track_reader(d);
            }
            let delta_b = rec.active.approx_bytes();
            let mut state = FtsIndexState {
                base: rec.base,
                deltas: rec.deltas,
                frozen: Vec::new(),
                active: rec.active,
                replay_from: rec.replay_from,
                lower: rec.lower,
                upper: rec.upper,
                building: false,
                dropped: false,
                accounted_bytes: 0,
            };
            let mem_b = state.current_memory_bytes();
            state.accounted_bytes = mem_b;
            self.adjust_bytes(0, mem_b, 0, delta_b);
            let id = rec.def.id;
            let table = rec.def.table;
            let live = Arc::new(LiveFts::new(rec.def, rec.columns, state));
            reg.by_id.insert(id, live);
            let vec = reg.by_table.entry(table).or_default();
            if !vec.contains(&id) {
                vec.push(id);
                vec.sort();
            }
        }
    }

    /// Removes an index from the store (on `DROP INDEX`, `DROP TABLE`, or failed build), marking
    /// it dropped and releasing its accounted memory bytes.
    pub(crate) fn remove(&self, id: IndexId) {
        let removed = {
            let mut reg = write(&self.registry);
            let Some(live) = reg.by_id.remove(&id) else {
                return;
            };
            if let Some(vec) = reg.by_table.get_mut(&live.def.table) {
                vec.retain(|&i| i != id);
                if vec.is_empty() {
                    reg.by_table.remove(&live.def.table);
                }
            }
            live
        };
        let old_snap = {
            let mut st = engine_lock(&removed.state);
            st.dropped = true;
            let old_mem = st.accounted_bytes;
            let old_delta = st.current_delta_bytes();
            st.base = None;
            st.deltas.clear();
            st.frozen.clear();
            st.active = FtsDelta::empty();
            st.accounted_bytes = 0;
            self.adjust_bytes(old_mem, 0, old_delta, 0);
            removed.publish_locked(&st)
        };
        drop(old_snap);
    }

    /// Notes that the manifest raised `replay_from` for `id` (e.g., on empty bulk load).
    pub(crate) fn note_replay_from_raised(&self, id: IndexId, replay_from: Timestamp) {
        let Some(live) = self.get(id) else {
            return;
        };
        let mut st = engine_lock(&live.state);
        if !st.dropped {
            st.replay_from = st.replay_from.max(replay_from);
        }
    }

    /// Prepares full-text row changes (`old_doc_len` -> `new_doc`) for all `writes` outside
    /// `CommitSection`, skipping unchanged indexed text columns (`ADR-0031`).
    pub(crate) fn prepare_for_writes(
        &self,
        writes: &BTreeMap<(TableId, RowId), WriteOp>,
        read_ts: Timestamp,
        table_def: impl Fn(TableId) -> Result<Arc<TableDef>>,
        reader_of: impl Fn(TableId) -> Result<Arc<dyn TableReader>>,
    ) -> Result<PreparedFtsCommit> {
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

            // Collect union of indexed columns on this table and row IDs needing pre-images.
            let mut cols: Vec<ColumnId> = indexes
                .iter()
                .flat_map(|ix| ix.columns.iter().copied())
                .collect();
            cols.sort();
            cols.dedup();

            let mut need_old: Vec<RowId> = Vec::new();
            for &(rid, op) in &ops {
                match op {
                    WriteOp::Update(..) | WriteOp::Delete(..) => need_old.push(rid),
                    WriteOp::Patch(_, patch_cols, _, _) => {
                        if patch_cols.iter().any(|c| cols.contains(c)) {
                            need_old.push(rid);
                        }
                    }
                    WriteOp::Insert(..) | WriteOp::Cancelled => {}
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
            let mut prepared = PreparedFtsCommit {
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

        Ok(PreparedFtsCommit {
            prepared_indexes,
            by_index,
            prebuilt_deltas: Vec::new(),
        })
    }

    /// Prepares full-text deltas for one table using shared pre-fetched projected pre-images from
    /// `Txn::prepare()`.
    pub(crate) fn prepare_table_with_preimages(
        &self,
        indexes: &[Arc<LiveFts>],
        ops: &[(RowId, &WriteOp)],
        def: &TableDef,
        proj_cols: &[ColumnId],
        old_by_row: &BTreeMap<RowId, Vec<Value>>,
        prepared: &mut PreparedFtsCommit,
    ) {
        if indexes.is_empty() {
            return;
        }
        let mut old_title = String::new();
        let mut old_body = String::new();
        let mut new_title = String::new();
        let mut new_body = String::new();
        let mut scratch = FtsInsertScratch::default();

        for ix in indexes {
            prepared.prepared_indexes.insert(ix.def.id);
            let col_indices: Vec<usize> = ix
                .columns
                .iter()
                .map(|c| {
                    proj_cols
                        .binary_search(c)
                        .expect("fts column in projection")
                })
                .collect();
            let mut changes = Vec::with_capacity(ops.len());
            for &(rid, op) in ops {
                match op {
                    WriteOp::Insert(row) => {
                        extract_title_body_into(
                            row,
                            def,
                            &ix.columns,
                            &mut new_title,
                            &mut new_body,
                        );
                        let doc = PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                        changes.push(FtsRowChange {
                            row_id: rid.sequence,
                            old_doc_len: None,
                            new_doc: Some(doc),
                        });
                    }
                    WriteOp::Update(row, _) => {
                        extract_title_body_into(
                            row,
                            def,
                            &ix.columns,
                            &mut new_title,
                            &mut new_body,
                        );
                        if let Some(vals) = old_by_row.get(&rid) {
                            extract_title_body_from_slice(
                                vals,
                                &col_indices,
                                &mut old_title,
                                &mut old_body,
                            );
                            if old_title == new_title && old_body == new_body {
                                continue;
                            }
                            let old_dl = PreparedFtsDoc::doc_len_of_text(
                                &old_title,
                                &old_body,
                                &mut scratch,
                            );
                            let doc =
                                PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                            changes.push(FtsRowChange {
                                row_id: rid.sequence,
                                old_doc_len: Some(old_dl),
                                new_doc: Some(doc),
                            });
                        } else {
                            let doc =
                                PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                            changes.push(FtsRowChange {
                                row_id: rid.sequence,
                                old_doc_len: None,
                                new_doc: Some(doc),
                            });
                        }
                    }
                    WriteOp::Patch(row, patch_cols, _, _) => {
                        if !patch_cols.iter().any(|c| ix.columns.contains(c)) {
                            continue;
                        }
                        extract_title_body_into(
                            row,
                            def,
                            &ix.columns,
                            &mut new_title,
                            &mut new_body,
                        );
                        if let Some(vals) = old_by_row.get(&rid) {
                            extract_title_body_from_slice(
                                vals,
                                &col_indices,
                                &mut old_title,
                                &mut old_body,
                            );
                            if old_title == new_title && old_body == new_body {
                                continue;
                            }
                            let old_dl = PreparedFtsDoc::doc_len_of_text(
                                &old_title,
                                &old_body,
                                &mut scratch,
                            );
                            let doc =
                                PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                            changes.push(FtsRowChange {
                                row_id: rid.sequence,
                                old_doc_len: Some(old_dl),
                                new_doc: Some(doc),
                            });
                        } else {
                            let doc =
                                PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                            changes.push(FtsRowChange {
                                row_id: rid.sequence,
                                old_doc_len: None,
                                new_doc: Some(doc),
                            });
                        }
                    }
                    WriteOp::Delete(..) => {
                        let Some(vals) = old_by_row.get(&rid) else {
                            continue;
                        };
                        extract_title_body_from_slice(
                            vals,
                            &col_indices,
                            &mut old_title,
                            &mut old_body,
                        );
                        let old_dl =
                            PreparedFtsDoc::doc_len_of_text(&old_title, &old_body, &mut scratch);
                        changes.push(FtsRowChange {
                            row_id: rid.sequence,
                            old_doc_len: Some(old_dl),
                            new_doc: None,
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

    /// Prepares full-text deltas for one ready FTS index using `snap.doc_lens_at_upper_sorted`
    /// instead of reading old text columns from LSM storage and re-tokenizing them.
    ///
    /// Sound under Snapshot Isolation / First-Committer-Wins (`snap.upper >= read_ts`): any
    /// concurrent committed write to `rid` after `read_ts` aborts this transaction at validation
    /// before `apply_prepared` ever runs; otherwise `snap`'s `doc_len` equals the row's length at
    /// `read_ts`.
    pub(crate) fn prepare_index_with_snapshot(
        &self,
        ix: &LiveFts,
        snap: &FtsSnapshot,
        ops: &[(RowId, &WriteOp)],
        def: &TableDef,
        prepared: &mut PreparedFtsCommit,
    ) -> Result<()> {
        prepared.prepared_indexes.insert(ix.def.id);
        let mut need_old_ids: Vec<u64> = Vec::new();
        for &(rid, op) in ops {
            match op {
                WriteOp::Update(..) | WriteOp::Delete(..) => need_old_ids.push(rid.sequence),
                WriteOp::Patch(_, patch_cols, _, _) => {
                    if patch_cols.iter().any(|c| ix.columns.contains(c)) {
                        need_old_ids.push(rid.sequence);
                    }
                }
                WriteOp::Insert(_) | WriteOp::Cancelled => {}
            }
        }
        let old_dls = snap.doc_lens_at_upper_sorted(&need_old_ids)?;
        let mut old_cursor = 0usize;
        let mut new_title = String::new();
        let mut new_body = String::new();
        let mut scratch = FtsInsertScratch::default();
        let mut changes = Vec::with_capacity(ops.len());

        for &(rid, op) in ops {
            match op {
                WriteOp::Insert(row) => {
                    extract_title_body_into(row, def, &ix.columns, &mut new_title, &mut new_body);
                    let doc = PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                    changes.push(FtsRowChange {
                        row_id: rid.sequence,
                        old_doc_len: None,
                        new_doc: Some(doc),
                    });
                }
                WriteOp::Update(row, _) => {
                    let old_dl = old_dls[old_cursor];
                    old_cursor += 1;
                    extract_title_body_into(row, def, &ix.columns, &mut new_title, &mut new_body);
                    let doc = PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                    changes.push(FtsRowChange {
                        row_id: rid.sequence,
                        old_doc_len: old_dl,
                        new_doc: Some(doc),
                    });
                }
                WriteOp::Patch(row, patch_cols, _, _) => {
                    if !patch_cols.iter().any(|c| ix.columns.contains(c)) {
                        continue;
                    }
                    let old_dl = old_dls[old_cursor];
                    old_cursor += 1;
                    extract_title_body_into(row, def, &ix.columns, &mut new_title, &mut new_body);
                    let doc = PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                    changes.push(FtsRowChange {
                        row_id: rid.sequence,
                        old_doc_len: old_dl,
                        new_doc: Some(doc),
                    });
                }
                WriteOp::Delete(..) => {
                    let old_dl = old_dls[old_cursor];
                    old_cursor += 1;
                    if let Some(dl) = old_dl {
                        changes.push(FtsRowChange {
                            row_id: rid.sequence,
                            old_doc_len: Some(dl),
                            new_doc: None,
                        });
                    }
                }
                WriteOp::Cancelled => {}
            }
        }
        debug_assert_eq!(old_cursor, old_dls.len());
        if !changes.is_empty() {
            prepared.by_index.push((ix.def.id, changes));
        }
        Ok(())
    }

    /// Applies prepared full-text changes inside `CommitSection` (leaf lock only, never blocks
    /// on VFS I/O). Returns `(retired_snapshots, needs_maintenance)` so the caller drops old
    /// snapshots and wakes maintenance tasks *outside* `CommitSection`.
    pub(crate) fn apply_prepared(
        &self,
        commit_ts: Timestamp,
        prepared: PreparedFtsCommit,
    ) -> (Vec<Arc<FtsSnapshot>>, bool) {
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
                let old_delta = st.current_delta_bytes();
                let old_mem = st.accounted_bytes;
                let applied = st.active.apply_batch(commit_ts, &changes);
                if applied > 0 {
                    st.upper = st.upper.max(commit_ts);
                    if !st.building && st.active.approx_bytes() >= self.max_delta_bytes {
                        let frozen = std::mem::replace(&mut st.active, FtsDelta::empty());
                        st.frozen.push(Arc::new(frozen));
                        needs_maint = true;
                    }
                    let new_mem = st.current_memory_bytes();
                    let new_delta = st.current_delta_bytes();
                    st.accounted_bytes = new_mem;
                    self.adjust_bytes(old_mem, new_mem, old_delta, new_delta);
                } else {
                    st.upper = st.upper.max(commit_ts);
                }
                live.publish_locked(&st)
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
            delta.min_ts = commit_ts;
            delta.max_ts = commit_ts;
            let mut dirty = rizzdb_index::pbitmap::PBitmap::new();
            for (_, bm) in delta.dirty_by_ts.iter() {
                for r in bm.iter() {
                    dirty.insert(r);
                }
            }
            for r in delta.written.iter() {
                dirty.insert(r);
            }
            for r in delta.deleted.iter() {
                dirty.insert(r);
            }
            delta.dirty_by_ts = rizzdb_index::pmap::PMap::new();
            if !dirty.is_empty() {
                delta.dirty_by_ts.insert(commit_ts, dirty);
            }
            delta.recompute_approx_bytes();
            let old_snap = {
                let mut st = engine_lock(&live.state);
                if st.dropped {
                    continue;
                }
                let old_delta = st.current_delta_bytes();
                let old_mem = st.accounted_bytes;
                st.upper = st.upper.max(commit_ts);
                if !st.building
                    && st.active.approx_bytes() + delta.approx_bytes() >= self.max_delta_bytes
                {
                    if !st.active.is_empty() {
                        let frozen = std::mem::replace(&mut st.active, FtsDelta::empty());
                        st.frozen.push(Arc::new(frozen));
                    }
                    st.frozen.push(Arc::new(delta));
                    needs_maint = true;
                } else {
                    st.active.merge_from(&delta);
                }
                let new_mem = st.current_memory_bytes();
                let new_delta = st.current_delta_bytes();
                st.accounted_bytes = new_mem;
                self.adjust_bytes(old_mem, new_mem, old_delta, new_delta);
                live.publish_locked(&st)
            };
            if let Some(s) = old_snap {
                retired.push(s);
            }
        }

        (retired, needs_maint)
    }

    /// Prunes settled dirty timestamps `<= horizon` from active deltas across all live FTS indexes.
    pub(crate) fn prune_horizon(&self, horizon: Timestamp) {
        let mut retired = Vec::new();
        for live in self.all_indexes() {
            let old_snap = {
                let mut st = engine_lock(&live.state);
                if st.dropped || st.building {
                    continue;
                }
                let old_delta = st.current_delta_bytes();
                let old_mem = st.accounted_bytes;
                st.active.prune_dirty_up_to(horizon);
                st.lower = st.lower.max(horizon).min(st.upper);
                let new_mem = st.current_memory_bytes();
                let new_delta = st.current_delta_bytes();
                st.accounted_bytes = new_mem;
                self.adjust_bytes(old_mem, new_mem, old_delta, new_delta);
                live.publish_locked(&st)
            };
            if let Some(s) = old_snap {
                retired.push(s);
            }
        }
        drop(retired);
    }

    /// Caps LSM GC `horizon` for `table` at `min(replay_from)` across all live FTS indexes on
    /// `table` (`ADR-0083`). Returns `(capped_horizon, needs_maint)`.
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
        live: &LiveFts,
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
                let frozen = std::mem::replace(&mut st.active, FtsDelta::empty());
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
                            let mut st = engine_lock(&live.state);
                            if !st.dropped {
                                st.replay_from = st.replay_from.max(target);
                            }
                            true
                        }
                    } else {
                        false
                    }
                };
                Ok(raised)
            }
        }
    }

    /// Flushes the oldest frozen `FtsDelta` of `live` to an immutable `.seg` file and registers it
    /// in the manifest via `IndexSegmentsEdit::Flush`.
    pub(crate) fn flush_oldest_frozen(
        &self,
        live: &LiveFts,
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

        lsm_env.make_durable(delta.max_ts)?;

        let fid = alloc_segment_file_id(manifest)?;
        let as_base = !has_base && !has_deltas && delta.deleted.is_empty();
        let seg_ref = match flush_fts_delta_to_segment(
            vfs,
            fid,
            live.def.id,
            live.def.table,
            &live.columns,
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

        let reader = match FtsSegmentReader::open(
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
                    family: IndexSegmentFamily::Fulltext,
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
            let old_delta = st.current_delta_bytes();
            let old_mem = st.accounted_bytes;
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
            let new_mem = st.current_memory_bytes();
            let new_delta = st.current_delta_bytes();
            st.accounted_bytes = new_mem;
            self.adjust_bytes(old_mem, new_mem, old_delta, new_delta);
            live.publish_locked(&st)
        };
        drop(old_snap);
        Ok(true)
    }

    /// Merges full-text `.seg` files according to `ADR-0083` (`plan_merge`: max 1 base + 4 deltas;
    /// 2% base-merge threshold).
    pub(crate) fn merge_if_needed(
        &self,
        live: &LiveFts,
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
        let merged_ref = match merge_fts_segments(
            vfs,
            fid,
            live.def.id,
            live.def.table,
            &live.columns,
            if into_base { base.as_deref() } else { None },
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

        let reader = match FtsSegmentReader::open(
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
            let old_delta = st.current_delta_bytes();
            let old_mem = st.accounted_bytes;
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
            let new_mem = st.current_memory_bytes();
            let new_delta = st.current_delta_bytes();
            st.accounted_bytes = new_mem;
            self.adjust_bytes(old_mem, new_mem, old_delta, new_delta);
            live.publish_locked(&st)
        };
        drop(base);
        drop(deltas);
        drop(old_snap);
        lock_manifest(manifest).0.cleanup();
        Ok(true)
    }

    /// Runs one maintenance pass for a single full-text index.
    pub(crate) fn maintain_one(
        &self,
        live: &LiveFts,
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

    /// Runs maintenance across all live full-text indexes (manual maintenance mode).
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

    /// Installs `EditOp::IndexSegments::Set` in the manifest for a newly created full-text index.
    ///
    /// On `Ok(false)` (concurrent `DROP INDEX`) or `Err(_)`, caller MUST drop any open
    /// `base_reader` before removing/retiring `base` (`ADR-0036`).
    pub(crate) fn install_created_manifest(
        &self,
        live: &LiveFts,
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
            family: IndexSegmentFamily::Fulltext,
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

    /// Builds the initial base `.seg` file for `CREATE FULLTEXT INDEX` (or recovery rebuild) using
    /// parallel 64-bit shards on clean column runs or streaming projected scans, spilling temp
    /// `.seg` files whenever `estimated_bytes >= spill_cap` so memory stays strictly bounded with
    /// zero size cap and zero `scan_fallback`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_base_segment(
        &self,
        def: &IndexDef,
        columns: &[ColumnId],
        table_def: &TableDef,
        reader: &dyn TableReader,
        lsm_storage: Option<&LsmStorage>,
        executor: Option<&dyn crate::Executor>,
        at_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
    ) -> Result<Option<Arc<FtsSegmentReader>>> {
        build_fts_base_segment_with_cache(
            def,
            columns,
            table_def,
            reader,
            lsm_storage,
            executor,
            at_ts,
            vfs,
            manifest,
            &self.cache,
            self.max_delta_bytes,
        )
    }

    /// Freezes active deltas across all live non-building FTS indexes inside `capture_checkpoint`
    /// (`CommitSection` held, O(1) per index).
    pub(crate) fn freeze_for_checkpoint(&self) -> (Vec<CapturedFtsIndex>, Vec<Arc<FtsSnapshot>>) {
        let mut captured = Vec::new();
        let mut retired = Vec::new();
        for live in self.all_indexes() {
            let mut st = engine_lock(&live.state);
            if st.dropped || st.building {
                continue;
            }
            if !st.active.is_empty() {
                let frozen = std::mem::replace(&mut st.active, FtsDelta::empty());
                st.frozen.push(Arc::new(frozen));
                if let Some(old) = live.publish_locked(&st) {
                    retired.push(old);
                }
            }
            captured.push(CapturedFtsIndex {
                live: Arc::clone(&live),
                frozen_up_to: st.frozen.clone(),
                has_base: st.base.is_some(),
                lower: st.lower,
            });
        }
        (captured, retired)
    }

    /// Flushes all remaining active/frozen FTS deltas on clean `Engine::close()` so clean reopen
    /// loads from manifest with zero WAL replay.
    pub(crate) fn flush_all_for_close(
        &self,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        close_ts: Timestamp,
        version_horizon: Timestamp,
    ) -> Result<()> {
        let (captured, retired) = self.freeze_for_checkpoint();
        drop(retired);
        if captured.is_empty() {
            return Ok(());
        }
        let mut _io_guards = Vec::with_capacity(captured.len());
        for b in &captured {
            _io_guards.push(b.live.lock_io());
        }
        let mut staged = Vec::with_capacity(captured.len());
        let mut ops = Vec::new();
        let mut any_file = false;
        for b in &captured {
            if engine_lock(&b.live.state).dropped {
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

/// Snapshot of one FTS index captured inside `capture_checkpoint` (`O(1)`).
pub(crate) struct CapturedFtsIndex {
    pub(crate) live: Arc<LiveFts>,
    pub(crate) frozen_up_to: Vec<Arc<FtsDelta>>,
    pub(crate) has_base: bool,
    pub(crate) lower: Timestamp,
}

/// Newly written FTS `.seg` files and manifest ops staged for a checkpoint install.
pub(crate) struct StagedFtsCheckpoint {
    pub(crate) live: Arc<LiveFts>,
    pub(crate) flushed_frozen: Vec<(Arc<FtsDelta>, IndexSegmentRef, Arc<FtsSegmentReader>)>,
    pub(crate) ops: Vec<EditOp>,
}

impl CapturedFtsIndex {
    /// Stages any un-flushed frozen deltas (or `RaiseReplayFrom`) for `checkpoint_ts` while the
    /// caller holds `self.live.lock_io()`.
    pub(crate) fn stage_for_checkpoint(
        &self,
        checkpoint_ts: Timestamp,
        vfs: &dyn Vfs,
        manifest: &EngineMutex<Checkpointer>,
        cache: &Arc<dyn SegmentCache>,
        version_horizon: Timestamp,
    ) -> Result<StagedFtsCheckpoint> {
        let (manifest_replay_from, manifest_has_base, manifest_has_deltas, manifest_present) = {
            let (c, _rank) = lock_manifest(manifest);
            match c.current().index_segments.get(&self.live.def.id) {
                Some(entry) => (
                    entry.replay_from,
                    entry.base.is_some(),
                    !entry.deltas.is_empty(),
                    true,
                ),
                None => (Timestamp::ZERO, false, false, false),
            }
        };

        let (live_dropped, live_has_base, live_lower, still_frozen): (
            bool,
            bool,
            Timestamp,
            Vec<Arc<FtsDelta>>,
        ) = {
            let st = engine_lock(&self.live.state);
            (
                st.dropped,
                st.base.is_some(),
                st.lower,
                self.frozen_up_to
                    .iter()
                    .filter(|cap| {
                        st.frozen.iter().any(|cur| Arc::ptr_eq(cur, cap))
                            && cap.max_ts > manifest_replay_from
                    })
                    .cloned()
                    .collect(),
            )
        };

        let mut flushed_frozen = Vec::new();
        let mut ops = Vec::new();
        if live_dropped {
            return Ok(StagedFtsCheckpoint {
                live: Arc::clone(&self.live),
                flushed_frozen,
                ops,
            });
        }

        if still_frozen.is_empty() {
            if manifest_present && manifest_replay_from < checkpoint_ts {
                ops.push(EditOp::IndexSegments {
                    index: self.live.def.id,
                    edit: IndexSegmentsEdit::RaiseReplayFrom {
                        replay_from: checkpoint_ts,
                    },
                });
            }
            return Ok(StagedFtsCheckpoint {
                live: Arc::clone(&self.live),
                flushed_frozen,
                ops,
            });
        }

        let mut has_base = manifest_has_base || live_has_base || self.has_base;
        let mut has_deltas = manifest_has_deltas;
        let lower = live_lower.max(self.lower);
        let last_idx = still_frozen.len() - 1;

        let cleanup_partial =
            |flushed: Vec<(Arc<FtsDelta>, IndexSegmentRef, Arc<FtsSegmentReader>)>,
             extra_fid: Option<FileId>| {
                for (_, sr, r) in flushed {
                    drop(r);
                    let _ = vfs.remove(&file_name(sr.file.id, FileKind::IndexSegment));
                }
                if let Some(fid) = extra_fid {
                    let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                }
            };

        for (i, delta) in still_frozen.into_iter().enumerate() {
            let fid = match alloc_segment_file_id(manifest) {
                Ok(fid) => fid,
                Err(e) => {
                    cleanup_partial(flushed_frozen, None);
                    return Err(e);
                }
            };
            let as_base = !has_base && !has_deltas && delta.deleted.is_empty();
            let seg_ref = match flush_fts_delta_to_segment(
                vfs,
                fid,
                self.live.def.id,
                self.live.def.table,
                &self.live.columns,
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
            let reader = match FtsSegmentReader::open(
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
                    family: IndexSegmentFamily::Fulltext,
                    segment: seg_ref,
                    replay_from: rf,
                },
            });
            flushed_frozen.push((delta, seg_ref, reader));
        }

        Ok(StagedFtsCheckpoint {
            live: Arc::clone(&self.live),
            flushed_frozen,
            ops,
        })
    }
}

impl StagedFtsCheckpoint {
    /// Commits staged checkpoint segment readers into memory after the manifest install succeeds.
    pub(crate) fn commit_in_memory(self, store: &FtsStore, checkpoint_ts: Timestamp) {
        for (_, _, reader) in &self.flushed_frozen {
            store.track_reader(reader);
        }
        let old_snap = {
            let mut st = engine_lock(&self.live.state);
            if st.dropped {
                return;
            }
            let old_delta = st.current_delta_bytes();
            let old_mem = st.accounted_bytes;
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
            let new_mem = st.current_memory_bytes();
            let new_delta = st.current_delta_bytes();
            st.accounted_bytes = new_mem;
            store.adjust_bytes(old_mem, new_mem, old_delta, new_delta);
            self.live.publish_locked(&st)
        };
        drop(old_snap);
    }

    /// Cleans up newly written `.seg` files before a manifest install attempt.
    pub(crate) fn abort_files(self, vfs: &dyn Vfs) {
        for (_, seg_ref, reader) in self.flushed_frozen {
            drop(reader);
            let _ = vfs.remove(&file_name(seg_ref.file.id, FileKind::IndexSegment));
        }
    }
}

/// A recovered segmented FTS index handed from `recovery::open` to `EngineInner::from_parts`.
pub(crate) struct RecoveredFtsLive {
    pub(crate) def: IndexDef,
    pub(crate) columns: Vec<ColumnId>,
    pub(crate) base: Option<Arc<FtsSegmentReader>>,
    pub(crate) deltas: Vec<Arc<FtsSegmentReader>>,
    pub(crate) active: FtsDelta,
    pub(crate) replay_from: Timestamp,
    pub(crate) lower: Timestamp,
    pub(crate) upper: Timestamp,
}

/// In-flight recovery state for one manifest-loaded segmented FTS index.
pub(crate) struct RecoveredFtsSeg {
    pub(crate) def: IndexDef,
    pub(crate) columns: Vec<ColumnId>,
    pub(crate) base: Option<Arc<FtsSegmentReader>>,
    pub(crate) deltas: Vec<Arc<FtsSegmentReader>>,
    pub(crate) active: FtsDelta,
    pub(crate) spilled: Vec<(IndexSegmentRef, Arc<FtsSegmentReader>)>,
    pub(crate) replay_from: Timestamp,
    pub(crate) lower: Timestamp,
    pub(crate) bytes_read: u64,
}

/// Opens all `.seg` files listed in `entry` for a recovered `IndexSegmentFamily::Fulltext` index.
pub(crate) fn open_fts_entry(
    def: &IndexDef,
    columns: Vec<ColumnId>,
    entry: &IndexSegmentsEntry,
    vfs: &dyn Vfs,
    cache: &Arc<dyn SegmentCache>,
) -> Result<RecoveredFtsSeg> {
    let mut bytes_read = 0u64;
    let base = match &entry.base {
        Some(sr) => {
            let r = Arc::new(FtsSegmentReader::open(
                vfs,
                sr,
                &FtsSegmentExpect {
                    index: def.id,
                    table: def.table,
                    columns: columns.clone(),
                    is_base: true,
                },
                Arc::clone(cache),
            )?);
            bytes_read = bytes_read.saturating_add(sr.file.len);
            Some(r)
        }
        None => None,
    };
    let mut deltas = Vec::with_capacity(entry.deltas.len());
    for sr in &entry.deltas {
        let r = Arc::new(FtsSegmentReader::open(
            vfs,
            sr,
            &FtsSegmentExpect {
                index: def.id,
                table: def.table,
                columns: columns.clone(),
                is_base: false,
            },
            Arc::clone(cache),
        )?);
        bytes_read = bytes_read.saturating_add(sr.file.len);
        deltas.push(r);
    }
    let lower = base
        .as_ref()
        .map(|b| b.meta().lower_ts)
        .into_iter()
        .chain(deltas.iter().map(|d| d.meta().lower_ts))
        .max()
        .unwrap_or(entry.replay_from);
    Ok(RecoveredFtsSeg {
        def: def.clone(),
        columns,
        base,
        deltas,
        active: FtsDelta::empty(),
        spilled: Vec::new(),
        replay_from: entry.replay_from,
        lower,
        bytes_read,
    })
}

/// Lazy per-chunk cache of interned FTS `(term_id, rel_pos)` spans for dictionary-encoded text
/// columns (`ColumnVec::Dict`), upgraded to [`FtsBulkBuilder64`].
struct DictTerms64 {
    /// `(start, len, slots)` into `pool`, or `(u32::MAX, 0, 0)` until first observed.
    ranges: Vec<(u32, u32, u32)>,
    pool: Vec<(u32, u32)>,
}

impl DictTerms64 {
    const UNINIT: u32 = u32::MAX;

    fn new(n_codes: usize) -> Self {
        Self {
            ranges: vec![(Self::UNINIT, 0, 0); n_codes],
            pool: Vec::new(),
        }
    }

    #[inline]
    fn feed(&mut self, code: u32, text: &str, is_title: bool, builder: &mut FtsBulkBuilder64) {
        let idx = code as usize;
        let (mut start, mut len, mut slots) = self.ranges[idx];
        if start == Self::UNINIT {
            start = self.pool.len() as u32;
            slots = builder.intern_text_into(text, &mut self.pool);
            len = (self.pool.len() as u32) - start;
            self.ranges[idx] = (start, len, slots);
        }
        if slots > 0 || len > 0 {
            let s = start as usize;
            builder.add_interned_terms(&self.pool[s..s + len as usize], slots, is_title);
        }
    }
}

enum DecodedTextCol64 {
    Dict { col: Column, cache: DictTerms64 },
    Other(Column),
}

impl DecodedTextCol64 {
    fn from_column(col: Column) -> Self {
        if let ColumnVec::Dict(d) = col.data() {
            let n = d.code_count();
            Self::Dict {
                col,
                cache: DictTerms64::new(n),
            }
        } else {
            Self::Other(col)
        }
    }

    #[inline]
    fn feed_row(&mut self, row: usize, is_title: bool, builder: &mut FtsBulkBuilder64) {
        match self {
            Self::Dict { col, cache } => {
                if !col.validity()[row] {
                    return;
                }
                if let ColumnVec::Dict(d) = col.data() {
                    let code = d.codes[row];
                    cache.feed(code, d.string(code), is_title, builder);
                }
            }
            Self::Other(col) => {
                if !col.validity()[row] {
                    return;
                }
                match col.data() {
                    ColumnVec::Text(v) => builder.add_text_field(&v[row], is_title),
                    ColumnVec::Json(v) => {
                        let _ = rizzdb_core::json_for_each_scalar(
                            &v[row],
                            rizzdb_core::MAX_JSON_FLATTEN_DEPTH,
                            |_path, sv| {
                                if let rizzdb_core::JsonScalarRef::Text(s) = sv {
                                    builder.add_text_field(s, is_title);
                                }
                            },
                        );
                    }
                    _ => {}
                }
            }
        }
    }
}

enum DecodedFtsCol64 {
    Regular(DecodedTextCol64),
    Shredded {
        parent_q_idx: Option<Vec<u32>>,
        text_subcols: Vec<DecodedTextCol64>,
        residual: Option<Column>,
    },
}

impl DecodedFtsCol64 {
    #[inline]
    fn feed_row(&mut self, row: usize, is_title: bool, builder: &mut FtsBulkBuilder64) {
        match self {
            Self::Regular(col) => col.feed_row(row, is_title, builder),
            Self::Shredded {
                parent_q_idx,
                text_subcols,
                residual,
            } => {
                let q_idx = match parent_q_idx {
                    None => row,
                    Some(map) => {
                        let q = map[row];
                        if q == u32::MAX {
                            return;
                        }
                        q as usize
                    }
                };
                for sc in text_subcols.iter_mut() {
                    sc.feed_row(q_idx, is_title, builder);
                }
                if let Some(res_col) = residual
                    && res_col.validity()[q_idx]
                    && let ColumnVec::Json(v) = res_col.data()
                {
                    let _ = rizzdb_core::json_for_each_scalar(
                        &v[q_idx],
                        rizzdb_core::MAX_JSON_FLATTEN_DEPTH,
                        |_path, sv| {
                            if let rizzdb_core::JsonScalarRef::Text(s) = sv {
                                builder.add_text_field(s, is_title);
                            }
                        },
                    );
                }
            }
        }
    }
}

fn build_fts_shard_from_groups64(
    groups: &[(std::sync::Arc<rizzdb_lsm::RunHandle>, usize)],
    unique_slots: &[usize],
    pos_to_col: &[usize],
    max_build_bytes: usize,
) -> Result<Option<SortedFtsShard64>> {
    let mut builder = FtsBulkBuilder64::new();
    let mut doc_ids: Vec<u32> = Vec::new();
    for (run, g_idx) in groups {
        let dir = run.groups()?;
        let g = &dir[*g_idx];
        crate::lsm::clean_group_doc_ids(run, *g_idx, g, &mut doc_ids)?;
        if doc_ids.is_empty() {
            continue;
        }
        let mut decoded: Vec<DecodedFtsCol64> = Vec::with_capacity(unique_slots.len());
        for &slot in unique_slots {
            let chunk =
                run.chunk_for_scan(*g_idx, rizzdb_lsm::group::ChunkId::Slot(slot as u16))?;
            let vc = chunk.slot();
            if let Some((subcols, residual)) = vc.shredded_parts() {
                let mut text_refs: Vec<(&str, &rizzdb_lsm::encoding::ValueChunk)> = subcols
                    .iter()
                    .filter(|sc| sc.data_type == rizzdb_core::DataType::Text)
                    .map(|sc| (sc.path, sc.chunk))
                    .collect();
                if residual.is_some() && !text_refs.is_empty() {
                    let col = vc
                        .decode_all_column()
                        .map_err(|reason| Error::StorageCorrupted {
                            file: run.name().to_owned(),
                            offset: 0,
                            reason,
                        })?;
                    decoded.push(DecodedFtsCol64::Regular(DecodedTextCol64::from_column(col)));
                } else {
                    text_refs.sort_by(|(a, _), (b, _)| a.split('.').cmp(b.split('.')));
                    let parent_q_idx = if vc.has_nulls() {
                        let mut map = Vec::with_capacity(doc_ids.len());
                        let mut q = 0u32;
                        for i in 0..doc_ids.len() {
                            if vc.is_valid(i) {
                                map.push(q);
                                q += 1;
                            } else {
                                map.push(u32::MAX);
                            }
                        }
                        Some(map)
                    } else {
                        None
                    };
                    let mut text_subcols = Vec::with_capacity(text_refs.len());
                    for (_, sc_chunk) in text_refs {
                        let col = sc_chunk.decode_all_column().map_err(|reason| {
                            Error::StorageCorrupted {
                                file: run.name().to_owned(),
                                offset: 0,
                                reason,
                            }
                        })?;
                        text_subcols.push(DecodedTextCol64::from_column(col));
                    }
                    let res_col = match residual {
                        Some(r) => Some(r.decode_all_column().map_err(|reason| {
                            Error::StorageCorrupted {
                                file: run.name().to_owned(),
                                offset: 0,
                                reason,
                            }
                        })?),
                        None => None,
                    };
                    decoded.push(DecodedFtsCol64::Shredded {
                        parent_q_idx,
                        text_subcols,
                        residual: res_col,
                    });
                }
            } else {
                let col = vc
                    .decode_all_column()
                    .map_err(|reason| Error::StorageCorrupted {
                        file: run.name().to_owned(),
                        offset: 0,
                        reason,
                    })?;
                decoded.push(DecodedFtsCol64::Regular(DecodedTextCol64::from_column(col)));
            }
        }

        for (j, &doc_id) in doc_ids.iter().enumerate() {
            builder.begin_doc();
            for (pos, &col_idx) in pos_to_col.iter().enumerate() {
                decoded[col_idx].feed_row(j, pos == 0, &mut builder);
            }
            builder.finish_doc(u64::from(doc_id));
        }
        if builder.estimated_bytes() > max_build_bytes {
            // Signal caller to fall back to bounded spilling scan so we never exceed budget.
            return Ok(None);
        }
    }
    Ok(Some(builder.into_sorted_shard()))
}

/// Builds a base full-text `.seg` file at `at_ts` with bounded memory (spilling temporary `.seg`
/// shards and streaming-merging them if the table exceeds `max_delta_bytes`, or using fast
/// parallel shards on clean column runs when within budget).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_fts_base_segment_with_cache(
    def: &IndexDef,
    columns: &[ColumnId],
    table_def: &TableDef,
    reader: &dyn TableReader,
    lsm_storage: Option<&LsmStorage>,
    executor: Option<&dyn crate::Executor>,
    at_ts: Timestamp,
    vfs: &dyn Vfs,
    manifest: &EngineMutex<Checkpointer>,
    cache: &Arc<dyn SegmentCache>,
    max_delta_bytes: u64,
) -> Result<Option<Arc<FtsSegmentReader>>> {
    let (unique_cols, pos_to_col) = dedup_fts_columns(columns);
    let unique_slots: Vec<usize> = unique_cols.iter().map(|c| c.index()).collect();
    let expect_base = FtsSegmentExpect {
        index: def.id,
        table: def.table,
        columns: columns.to_vec(),
        is_base: true,
    };
    let expect_delta = FtsSegmentExpect {
        index: def.id,
        table: def.table,
        columns: columns.to_vec(),
        is_base: false,
    };

    // Fast parallel shard path for clean column runs (used by `fts-probe` 200k-row build!).
    // Uses a generous in-memory shard cap (`(max_delta_bytes * 8).max(32 MiB)` when budget allows,
    // or `max_delta_bytes * 2` under tiny budgets) and automatically falls back to the spilling
    // streaming scan below if any shard exceeds budget!
    let fast_budget = (max_delta_bytes.saturating_mul(8)) as usize;
    if let Some(lsm) = lsm_storage
        && let Some(runs) = lsm.clean_column_runs_at(at_ts, &unique_slots)
        && unique_slots.iter().all(|&s| u16::try_from(s).is_ok())
    {
        let mut all_groups: Vec<(std::sync::Arc<rizzdb_lsm::RunHandle>, usize)> = Vec::new();
        for run in runs {
            for g_idx in 0..run.group_count() {
                all_groups.push((std::sync::Arc::clone(&run), g_idx));
            }
        }
        let workers = executor.map_or(0, crate::Executor::concurrent_workers);
        let fast_shards: Option<Vec<SortedFtsShard64>> = if workers >= 1 && all_groups.len() >= 4 {
            let num_shards = (1 + workers).min(4).min(all_groups.len() / 2);
            let per_shard_budget = (fast_budget / num_shards).max(64 * 1024);
            let total = all_groups.len();
            let mut tasks = Vec::with_capacity(num_shards);
            for s in 0..num_shards {
                let start = (s * total) / num_shards;
                let end = ((s + 1) * total) / num_shards;
                let slice = all_groups[start..end].to_vec();
                let slots = unique_slots.clone();
                let p2c = pos_to_col.clone();
                tasks.push(move || {
                    build_fts_shard_from_groups64(&slice, &slots, &p2c, per_shard_budget)
                });
            }
            let results =
                crate::executor::run_parallel(executor, crate::TaskName::Build(def.id), tasks)?;
            results.into_iter().collect()
        } else {
            build_fts_shard_from_groups64(&all_groups, &unique_slots, &pos_to_col, fast_budget)?
                .map(|s| vec![s])
        };

        if let Some(shards) = fast_shards {
            let total_docs: usize = shards.iter().map(|s| s.doc_lengths.len()).sum();
            if total_docs == 0 {
                return Ok(None);
            }
            let fid = alloc_segment_file_id(manifest)?;
            let base_ref = match write_fts_shards_to_segment(
                vfs, fid, def.id, def.table, columns, shards, true, at_ts,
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
            let base_reader =
                match FtsSegmentReader::open(vfs, &base_ref, &expect_base, Arc::clone(cache)) {
                    Ok(r) => Arc::new(r),
                    Err(e) => {
                        let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                        return Err(e);
                    }
                };
            return Ok(Some(base_reader));
        }
    }

    // General memory-bounded spilling scan (supports arbitrary 64-bit RowIds and arbitrary table
    // sizes under any memory budget with zero size cap and zero `scan_fallback`).
    let spill_cap = (max_delta_bytes.max(MIN_FTS_DELTA_BYTES)) as usize;
    let mut builder = FtsBulkBuilder64::new();
    let mut temp_segs: Vec<(IndexSegmentRef, Arc<FtsSegmentReader>)> = Vec::new();

    let cleanup_temps = |temps: Vec<(IndexSegmentRef, Arc<FtsSegmentReader>)>| {
        for (sr, r) in temps {
            drop(r);
            let _ = vfs.remove(&file_name(sr.file.id, FileKind::IndexSegment));
        }
    };

    let spill_builder = |builder: &mut FtsBulkBuilder64,
                         temps: &mut Vec<(IndexSegmentRef, Arc<FtsSegmentReader>)>|
     -> Result<()> {
        if builder.is_empty() {
            return Ok(());
        }
        let shard = std::mem::take(builder).into_sorted_shard();
        let fid = alloc_segment_file_id(manifest)?;
        let seg_ref = match write_fts_shards_to_segment(
            vfs,
            fid,
            def.id,
            def.table,
            columns,
            vec![shard],
            false,
            at_ts,
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                return Err(e);
            }
        };
        let r = match FtsSegmentReader::open_uncached(vfs, &seg_ref, &expect_delta) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                return Err(e);
            }
        };
        temps.push((seg_ref, r));
        Ok(())
    };

    let mut cursor = reader.scan(
        at_ts,
        crate::table::ScanRequest::columns(RowIdRange::all(), table_def, &unique_cols, &[]),
    )?;
    let mut title = String::new();
    let mut body = String::new();
    loop {
        let chunk = match cursor.next_chunk(4_096) {
            Ok(c) => c,
            Err(e) => {
                cleanup_temps(temp_segs);
                return Err(e);
            }
        };
        let batch = chunk
            .fetched
            .into_batch()
            .expect("projected scan gives batch");
        for (j, &row_id) in batch.row_ids.iter().enumerate() {
            title.clear();
            body.clear();
            if let Some(&col_idx) = pos_to_col.first() {
                append_column_text(&batch.columns[col_idx], j, &mut title);
            }
            for &col_idx in pos_to_col.iter().skip(1) {
                append_column_text(&batch.columns[col_idx], j, &mut body);
            }
            builder.add_doc(row_id.sequence, &title, &body);
            if builder.estimated_bytes() >= spill_cap
                && let Err(e) = spill_builder(&mut builder, &mut temp_segs)
            {
                cleanup_temps(temp_segs);
                return Err(e);
            }
        }
        if !chunk.more {
            break;
        }
    }

    if builder.is_empty() && temp_segs.is_empty() {
        return Ok(None);
    }

    let base_ref = if temp_segs.is_empty() {
        let shard = builder.into_sorted_shard();
        let fid = alloc_segment_file_id(manifest)?;
        match write_fts_shards_to_segment(
            vfs,
            fid,
            def.id,
            def.table,
            columns,
            vec![shard],
            true,
            at_ts,
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = vfs.remove(&file_name(fid, FileKind::IndexSegment));
                return Err(e);
            }
        }
    } else {
        if let Err(e) = spill_builder(&mut builder, &mut temp_segs) {
            cleanup_temps(temp_segs);
            return Err(e);
        }
        let readers: Vec<Arc<FtsSegmentReader>> =
            temp_segs.iter().map(|(_, r)| Arc::clone(r)).collect();
        let fid = match alloc_segment_file_id(manifest) {
            Ok(fid) => fid,
            Err(e) => {
                drop(readers);
                cleanup_temps(temp_segs);
                return Err(e);
            }
        };
        let merged = merge_fts_segments(
            vfs, fid, def.id, def.table, columns, None, &readers, true, at_ts,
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
    let base_reader = match FtsSegmentReader::open(vfs, &base_ref, &expect_base, Arc::clone(cache))
    {
        Ok(r) => Arc::new(r),
        Err(e) => {
            let _ = vfs.remove(&file_name(base_ref.file.id, FileKind::IndexSegment));
            return Err(e);
        }
    };
    Ok(Some(base_reader))
}

impl EngineInner {
    /// Commits `CREATE FULLTEXT INDEX`, pins `commit_ts` and registers a `building` handle before
    /// dropping `CommitSection`, builds the initial base `.seg` file at `commit_ts`, registers it
    /// in `manifest.index_segments`, and spawns its background `TaskName::Index` task.
    pub(crate) fn create_fulltext_index_inner(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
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
                let def = IndexDef {
                    id,
                    name: name.to_owned(),
                    table,
                    kind: IndexKind::Fulltext {
                        columns: columns.clone(),
                    },
                };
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
        self.ddl_append(&mut section, &create, "create_fulltext_index")?;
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
            .fts
            .register_building(def.clone(), columns.clone(), commit_ts);
        drop(section);
        drop(previous);

        // Catalog DDL is already durable in WAL; build base `.seg` and install into manifest
        // outside `CommitSection`.
        let _ = self.finish_staged_fts_build(&def, &table_def, &columns, commit_ts, &live);
        drop(pin);
        Ok((def.id, commit_ts))
    }

    /// Runs the post-section FTS base-segment build and manifest registration for a newly
    /// registered `building` full-text index (`ADR-0083`, `ADR-0060`).
    pub(crate) fn finish_staged_fts_build(
        &self,
        def: &IndexDef,
        table_def: &TableDef,
        columns: &[ColumnId],
        commit_ts: Timestamp,
        live: &Arc<LiveFts>,
    ) -> Result<()> {
        let Ok(_gate) = self.close.enter() else {
            self.fts.remove(def.id);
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

        let base_reader = match self.fts.build_base_segment(
            def,
            columns,
            table_def,
            reader.as_ref(),
            lsm,
            self.tasks.executor.as_deref(),
            commit_ts,
            self.vfs.as_ref(),
            &self.checkpoint.manifest,
        ) {
            Ok(b) => b,
            Err(e) => {
                // Remove unattached `building` handle so subsequent commits never leak memory;
                // reads return `NotCovered` and reopen cleanly builds the initial base segment.
                self.fts.remove(def.id);
                self.reconcile_memory_budget();
                return Err(e);
            }
        };

        let seg_ref = base_reader.as_ref().map(|r| r.segment_ref());
        match self.fts.install_created_manifest(
            live,
            def,
            seg_ref,
            commit_ts,
            &self.checkpoint.manifest,
            &self.lsm_env,
        ) {
            Ok(true) => {
                self.fts.finish_building(live, base_reader, commit_ts);
                self.add_rep(RepId::Index(def.id));
                self.spawn_task(RepId::Index(def.id));
                drop(_gate);
                if self.fts.get(def.id).is_none() {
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
                self.fts.remove(def.id);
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
                self.fts.remove(def.id);
                self.reconcile_memory_budget();
                Err(e)
            }
        }
    }
}

impl Engine {
    /// Creates an engine-managed persistent [`IndexKind::Fulltext`] index over `columns` of
    /// `table` (`columns[0]` receives 2× title boost in BM25).
    ///
    /// # Errors
    ///
    /// `UnknownTable`, `TableExists`, `InvalidSchema`, `Poisoned`, or VFS I/O errors.
    pub fn create_fulltext_index(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
    ) -> Result<(IndexId, Timestamp)> {
        self.inner.create_fulltext_index_inner(name, table, columns)
    }

    /// Searches a live [`IndexKind::Fulltext`] index by name, returning up to `limit` BM25-ranked
    /// visible rows at a consistent read-only MVCC snapshot.
    ///
    /// # Errors
    ///
    /// `InvalidQuery`, `Unsupported`, `NotCovered`, `SnapshotTooOld`, or storage read errors.
    pub fn fts_search(&self, index_name: &str, query: &str, limit: usize) -> Result<FtsHits> {
        self.begin_read_only()
            .fts_search(index_name, query, None, limit)
    }

    /// Returns statistics (`doc_count`, `vocab_size`, `memory_bytes`) for a live fulltext index.
    ///
    /// # Errors
    ///
    /// `InvalidQuery` / `UnknownIndex` if `index_name` is not a live fulltext index.
    pub fn fts_stats(&self, index_name: &str) -> Result<FtsStats> {
        let ro = self.begin_read_only();
        let idx_id = ro.index(index_name).ok_or_else(|| Error::InvalidQuery {
            message: format!("unknown fulltext index {index_name:?}"),
        })?;
        let live = self
            .inner
            .fts
            .get(idx_id)
            .ok_or(Error::UnknownIndex { index: idx_id })?;
        let snap = live
            .snapshot()
            .ok_or(Error::UnknownIndex { index: idx_id })?;
        Ok(FtsStats {
            doc_count: snap.doc_count(),
            vocab_size: snap.vocab_size(),
            memory_bytes: usize::try_from(snap.memory_bytes()).unwrap_or(usize::MAX),
        })
    }
}

type FtsExecOutput = (u64, Candidates, Vec<(RowId, f32)>, bool);

impl crate::Txn<'_> {
    /// Collects 64-bit own-write `(row_bm, row_map)` entries for `table`, including any spilled
    /// write-set entries.
    fn own_fts_writes(&self, table: TableId) -> Result<(Candidates, HashMap<u64, Option<Row>>)> {
        let mut bm = Candidates::new();
        let mut map = HashMap::new();
        let mut record = |id: RowId, op: &WriteOp| {
            bm.insert(id.sequence);
            let row = match op {
                WriteOp::Insert(r) | WriteOp::Update(r, _) | WriteOp::Patch(r, ..) => {
                    Some(r.clone())
                }
                WriteOp::Delete(..) | WriteOp::Cancelled => None,
            };
            map.insert(id.sequence, row);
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
                record(id, &op);
            }
        } else {
            for ((_, id), op) in self
                .state
                .writes
                .range((table, RowId::new(0))..)
                .take_while(|((t, _), _)| *t == table)
            {
                record(*id, op);
            }
        }
        Ok((bm, map))
    }

    /// Executes an exact 64-bit MVCC + own-writes FTS query against `live`'s wait-free
    /// `FtsSnapshot` (zero lock held during search, zero table-scan fallback).
    #[allow(clippy::too_many_arguments)]
    fn fts_exec_snapshot(
        &self,
        index: IndexId,
        table: TableId,
        table_def: &TableDef,
        columns: &[ColumnId],
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
        need_matched: bool,
        include_ties: bool,
    ) -> Result<FtsExecOutput> {
        let read_ts = self.snapshot.read_ts;
        let not_covered = |cov| Error::NotCovered {
            table,
            requested: read_ts,
            coverage: cov,
        };
        if self.is_staged_index(index) {
            return Err(not_covered(None));
        }
        let live = self
            .engine
            .fts
            .get(index)
            .ok_or_else(|| not_covered(None))?;
        let snap = live.snapshot().ok_or_else(|| not_covered(None))?;
        if !snap.covers(read_ts) {
            return Err(not_covered(Some(rizzdb_core::SnapshotInterval {
                lower: snap.lower,
                upper: snap.upper,
            })));
        }

        let (own_bm, own_map) = self.own_fts_writes(table)?;
        let dirty = snap.dirty_after(read_ts);

        // Clean fast path: zero commits after `read_ts` and zero own writes.
        if dirty.is_empty() && own_bm.is_empty() {
            if need_matched {
                let res = snap.search(query, within, limit, self.statement().get())?;
                let top = res
                    .top_docs
                    .into_iter()
                    .map(|(d, s)| (RowId::new(d), s))
                    .collect();
                return Ok((res.total_hits, res.matched, top, res.used_typo_fallback));
            }
            let (total, top_docs, typo) = if include_ties {
                snap.search_top_k_with_ties(query, within, limit, self.statement().get())?
            } else {
                snap.search_top_k(query, within, limit, self.statement().get())?
            };
            let top = top_docs
                .into_iter()
                .map(|(d, s)| (RowId::new(d), s))
                .collect();
            return Ok((total, Candidates::new(), top, typo));
        }

        // Exact MVCC + own-write overlay over ONLY `affected = dirty ∪ own_bm` (64-bit RowIds).
        let mut affected = dirty.clone();
        affected.or_assign(&own_bm);
        let mut overlay = FtsDelta::empty();
        let mut scratch = FtsInsertScratch::default();
        let mut title = String::new();
        let mut body = String::new();

        for (i, (&doc_id, opt_row)) in own_map.iter().enumerate() {
            if (i & 0x3f) == 0 {
                self.check_cancel()?;
            }
            if let Some(row) = opt_row {
                let resolved = crate::blobs::resolve_row_slots(
                    row,
                    columns,
                    self.engine.blob_reader.as_ref(),
                )?;
                extract_title_body_into(&resolved, table_def, columns, &mut title, &mut body);
                let doc = PreparedFtsDoc::from_text(&title, &body, &mut scratch);
                overlay.insert_overlay_doc(doc_id, &doc);
            }
        }

        let mut to_fetch = dirty;
        to_fetch.and_not_assign(&own_bm);
        if !to_fetch.is_empty() {
            let (unique_cols, pos_to_col) = dedup_fts_columns(columns);
            let reader = self.reader_of(table);
            let mut chunk = Vec::with_capacity(1_024.min(to_fetch.len() as usize));
            let mut iter = to_fetch.iter();
            loop {
                chunk.clear();
                for seq in iter.by_ref().take(1_024) {
                    chunk.push(RowId::new(seq));
                }
                if chunk.is_empty() {
                    break;
                }
                self.check_cancel()?;
                let batch = reader
                    .multi_get(
                        read_ts,
                        &chunk,
                        Projection::Columns {
                            def: table_def,
                            columns: &unique_cols,
                        },
                        crate::table::ReadCache::Fill,
                    )?
                    .into_batch()
                    .ok_or_else(|| Error::StorageCorrupted {
                        file: format!("table {table}"),
                        offset: 0,
                        reason: "projected multi_get did not return column batch".to_owned(),
                    })?;
                for (j, &row_id) in batch.row_ids.iter().enumerate() {
                    if (j & 0x3f) == 0 {
                        self.check_cancel()?;
                    }
                    title.clear();
                    body.clear();
                    if let Some(&col_idx) = pos_to_col.first() {
                        append_column_text(&batch.columns[col_idx], j, &mut title);
                    }
                    for &col_idx in pos_to_col.iter().skip(1) {
                        append_column_text(&batch.columns[col_idx], j, &mut body);
                    }
                    let doc = PreparedFtsDoc::from_text(&title, &body, &mut scratch);
                    overlay.insert_overlay_doc(row_id.sequence, &doc);
                }
            }
        }

        if need_matched {
            let res = snap.search_with_overlay(
                query,
                within,
                limit,
                &affected,
                &overlay,
                self.statement().get(),
            )?;
            let top = res
                .top_docs
                .into_iter()
                .map(|(d, s)| (RowId::new(d), s))
                .collect();
            Ok((res.total_hits, res.matched, top, res.used_typo_fallback))
        } else {
            let (total, top_docs, typo) = if include_ties {
                snap.search_top_k_with_ties_overlay(
                    query,
                    within,
                    limit,
                    &affected,
                    &overlay,
                    self.statement().get(),
                )?
            } else {
                snap.search_top_k_with_overlay(
                    query,
                    within,
                    limit,
                    &affected,
                    &overlay,
                    self.statement().get(),
                )?
            };
            let top = top_docs
                .into_iter()
                .map(|(d, s)| (RowId::new(d), s))
                .collect();
            Ok((total, Candidates::new(), top, typo))
        }
    }

    /// Returns the exact number of live documents matching `term` in fulltext index `idx_id`
    /// using a quoted single-term exact query (no prefix or typo fallback).
    pub(crate) fn fts_exact_term_count_by_id(&self, idx_id: IndexId, term: &str) -> Result<u64> {
        let version = self.effective_catalog_version();
        let def = self
            .catalog_view()
            .catalog
            .index_def(version, idx_id)?
            .clone();
        if !def.is_fulltext() {
            return Err(Error::Unsupported {
                message: format!("index {} is not a fulltext index", def.name),
            });
        }
        let table = def.table;
        let columns = def.fulltext_columns().to_vec();
        let quoted = format!("\"{term}\"");
        self.guarded(Some(table), || {
            let table_def = self.table_def_unguarded(table)?;
            let (total_hits, _, _, used_typo_fallback) = self.fts_exec_snapshot(
                idx_id, table, &table_def, &columns, &quoted, None, 1, false, false,
            )?;
            if used_typo_fallback {
                return Err(Error::StorageCorrupted {
                    file: format!("index {}", def.name),
                    offset: 0,
                    reason: format!("quoted exact FTS query {quoted:?} triggered typo fallback"),
                });
            }
            Ok(total_hits)
        })
    }

    /// Executes a full-text search against `index_name`, returning the exact total hit count,
    /// matched document set and up to `limit` BM25-ranked rows visible at the snapshot (with
    /// uncommitted own writes overlaid and rows conformed to the snapshot's schema).
    ///
    /// # Errors
    ///
    /// `InvalidQuery`, `Unsupported`, `NotCovered`, `SnapshotTooOld`, `StorageCorrupted`, or
    /// storage read errors.
    pub fn fts_search(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
    ) -> Result<FtsHits> {
        let idx_id = self.index(index_name).ok_or_else(|| Error::InvalidQuery {
            message: format!("unknown fulltext index {index_name:?}"),
        })?;
        let version = self.effective_catalog_version();
        let def = self
            .catalog_view()
            .catalog
            .index_def(version, idx_id)?
            .clone();
        if !def.is_fulltext() {
            return Err(Error::Unsupported {
                message: format!("index {index_name:?} is not a fulltext index"),
            });
        }
        let table = def.table;
        let columns = def.fulltext_columns().to_vec();
        self.guarded(Some(table), || {
            let table_def = self.table_def_unguarded(table)?;
            let (total_hits, matched, top_docs, used_typo_fallback) = self.fts_exec_snapshot(
                idx_id, table, &table_def, &columns, query, within, limit, true, false,
            )?;

            let mut hits = FtsHits {
                total_hits,
                used_typo_fallback,
                table_def: std::sync::Arc::unwrap_or_clone(table_def),
                rows: Vec::new(),
                matched,
                ids: Vec::new(),
            };
            if top_docs.is_empty() {
                return Ok(hits);
            }

            let (_, own_map) = self.own_fts_writes(table)?;
            let mut sorted_ids: Vec<RowId> = top_docs
                .iter()
                .filter_map(|&(id, _)| (!own_map.contains_key(&id.sequence)).then_some(id))
                .collect();
            sorted_ids.sort_unstable();
            sorted_ids.dedup();
            let by_id: HashMap<RowId, Row> = if sorted_ids.is_empty() {
                HashMap::new()
            } else {
                let conform = self.conformer(table)?;
                self.reader_of(table)
                    .multi_get(
                        self.snapshot().read_ts,
                        &sorted_ids,
                        Projection::Rows,
                        crate::table::ReadCache::Fill,
                    )?
                    .into_rows()
                    .into_iter()
                    .map(|(id, _ts, row)| (id, conform.row(row)))
                    .collect()
            };
            for (id, score) in top_docs {
                if let Some(opt_row) = own_map.get(&id.sequence) {
                    if let Some(row) = opt_row {
                        hits.rows.push((score, self.resolve_row(row.clone())?));
                        hits.ids.push(id);
                    }
                } else if let Some(row) = by_id.get(&id) {
                    hits.rows.push((score, self.resolve_row(row.clone())?));
                    hits.ids.push(id);
                }
            }
            Ok(hits)
        })
    }

    /// Returns up to `limit` BM25-ranked `(RowId, score)` pairs from the `FULLTEXT` index
    /// `index_name` restricted to `within` at the transaction's snapshot.
    ///
    /// # Errors
    ///
    /// `InvalidQuery`, `Unsupported`, `NotCovered`, `SnapshotTooOld`, `StorageCorrupted`, or
    /// catalog/storage errors.
    pub fn fts_rank_scored(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.fts_rank_scored_inner(index_name, query, within, limit, false)
    }

    /// Like [`Self::fts_rank_scored`], retaining every row whose BM25 score ties the `limit`-th
    /// highest score.
    ///
    /// # Errors
    ///
    /// As [`Self::fts_rank_scored`].
    pub fn fts_rank_scored_with_ties(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
    ) -> Result<Vec<(RowId, f32)>> {
        self.fts_rank_scored_inner(index_name, query, within, limit, true)
    }

    fn fts_rank_scored_inner(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
        include_ties: bool,
    ) -> Result<Vec<(RowId, f32)>> {
        let idx_id = self.index(index_name).ok_or_else(|| Error::InvalidQuery {
            message: format!("unknown fulltext index {index_name:?}"),
        })?;
        let version = self.effective_catalog_version();
        let def = self
            .catalog_view()
            .catalog
            .index_def(version, idx_id)?
            .clone();
        if !def.is_fulltext() {
            return Err(Error::Unsupported {
                message: format!("index {index_name:?} is not a fulltext index"),
            });
        }
        let table = def.table;
        let columns = def.fulltext_columns().to_vec();
        self.guarded(Some(table), || {
            let table_def = self.table_def_unguarded(table)?;
            let (_, _, top_docs, _) = self.fts_exec_snapshot(
                idx_id,
                table,
                &table_def,
                &columns,
                query,
                within,
                limit,
                false,
                include_ties,
            )?;
            Ok(top_docs)
        })
    }

    /// Returns up to `limit` BM25-ranked [`RowId`]s from the `FULLTEXT` index `index_name`
    /// restricted to `within`, without fetching row payloads from table storage.
    ///
    /// # Errors
    ///
    /// As [`Self::fts_rank_scored`].
    pub fn fts_rank(
        &self,
        index_name: &str,
        query: &str,
        within: Option<&Candidates>,
        limit: usize,
    ) -> Result<Vec<RowId>> {
        Ok(self
            .fts_rank_scored(index_name, query, within, limit)?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }
}
