//! Engine-managed persistent dynamic JSON path roaring-bitmap indexes (`ADR-0049`).
//!
//! Each `IndexKind::JsonBitmap` index is maintained automatically on `INSERT`/`UPDATE`/`PATCH`/
//! `DELETE` commits, persisted as a CRC32C-checked `jbm-{id:08}.jbm` file via the engine's
//! [`Vfs`] on `CREATE INDEX`, `checkpoint()`, and `close()` (only after WAL durability reaches
//! `persisted_ts`), and loaded directly from disk on `Engine::open()` when
//! `persisted_ts == visible_ts` (falling back to a full rebuild from the recovered table if
//! missing, stale, ahead of `visible_ts`, or corrupted).
//!
//! MVCC snapshot isolation and uncommitted write overlays are exact: `LiveJsonBitmap` records the
//! row IDs mutated by each recent commit, so a query at `snapshot.read_ts` excludes rows mutated
//! after `read_ts`, uncommitted own writes, and cardinality-overflow rows from bitmap math and
//! rechecks only those rows against the snapshot.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;

use rizzdb_base::sync::{Arc, AtomicBool, AtomicU64, Mutex, Ordering, RwLock, lock, read, write};
use rizzdb_core::{
    ColumnId, DataType, Error, IndexDef, IndexId, Json, Result, Row, RowId, TableId, Timestamp,
    Value, ValueRange, coerce_shredded_scalar, json_extract_scalar, json_extract_typed,
};
use rizzdb_index::RoaringBitmap;
use rizzdb_index::json_bitmap::{JsonBitmapIndex, JsonBitmapStats};
use rizzdb_index::pbitmap::Candidates;
use rizzdb_log::{CatalogChange, CatalogRecord, CommitRecord, MutationOp, Record, Vfs};

use crate::catalog::IndexEntry;
use crate::registry::{MaintenancePurpose, PinKind, SnapshotRegistry};
use crate::table::{Projection, RowIdRange};
use crate::txn::WriteOp;
use crate::{Engine, EngineInner};

/// Maximum number of recent commit entries retained per [`LiveJsonBitmap`] for snapshot rechecks.
/// Snapshots older than the oldest retained commit receive `Error::NotCovered` and fall back to
/// a scan.
const MAX_RECENT_COMMITS: usize = 4_096;

/// File name of a persisted dynamic JSON path bitmap index in the database directory.
pub(crate) fn jbm_filename(id: IndexId) -> String {
    format!("jbm-{:08}.jbm", id.get())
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

enum BufferedJbmOp {
    Delete(u32),
    Put { doc_id: u32, json: Option<Json> },
}

/// Internal state of a [`LiveJsonBitmap`] guarded by its `RwLock`.
struct LiveJsonBitmapState {
    index: JsonBitmapIndex,
    /// `Some(buf)` while `CREATE INDEX ... USING BITMAP (json_col)` is scanning the table outside
    /// `CommitSection`: concurrent commits append here and queries receive `NotCovered`.
    build_buffer: Option<Vec<(u64, Vec<BufferedJbmOp>)>>,
    /// Approximate heap bytes currently held in `build_buffer`.
    build_buffer_bytes: usize,
    /// Minimum snapshot `read_ts` covered by `recent_commits` (all commits with `ts > read_ts`
    /// are still present in `recent_commits`).
    min_covered_ts: u64,
    /// Commit timestamp -> doc IDs mutated by that commit.
    recent_commits: BTreeMap<u64, Vec<u32>>,
    /// True if any row with `row_id.sequence > u32::MAX` was observed on this index's table.
    has_u64_row_ids: bool,
    /// True if the initial backfill failed or `build_buffer` exceeded the memory budget; commits
    /// are not buffered and lookups fall back to table scans until reopen rebuilds the index.
    scan_fallback: bool,
}

fn jbm_ops_bytes(ops: &[BufferedJbmOp]) -> usize {
    32 + ops
        .iter()
        .map(|op| match op {
            BufferedJbmOp::Delete(_) => 24,
            BufferedJbmOp::Put { json, .. } => 48 + json.as_ref().map_or(0, |j| j.as_str().len()),
        })
        .sum::<usize>()
}

impl LiveJsonBitmapState {
    fn new(index: JsonBitmapIndex, min_covered_ts: u64, has_u64_row_ids: bool) -> Self {
        Self {
            index,
            build_buffer: None,
            build_buffer_bytes: 0,
            min_covered_ts,
            recent_commits: BTreeMap::new(),
            has_u64_row_ids,
            scan_fallback: false,
        }
    }

    fn building(min_covered_ts: u64, max_index_bytes: usize) -> Self {
        Self {
            index: JsonBitmapIndex::new().with_max_bytes(max_index_bytes),
            build_buffer: Some(Vec::new()),
            build_buffer_bytes: 0,
            min_covered_ts,
            recent_commits: BTreeMap::new(),
            has_u64_row_ids: false,
            scan_fallback: false,
        }
    }

    fn is_building(&self) -> bool {
        self.build_buffer.is_some()
    }

    fn uses_scan_fallback(&self) -> bool {
        self.is_building() || self.scan_fallback
    }

    fn dirty_after(&self, read_ts: u64) -> Option<RoaringBitmap> {
        if read_ts < self.min_covered_ts {
            return None;
        }
        let mut dirty = RoaringBitmap::new();
        for (_, docs) in self
            .recent_commits
            .range((Bound::Excluded(read_ts), Bound::Unbounded))
        {
            for &doc in docs {
                dirty.insert(doc);
            }
        }
        Some(dirty)
    }

    fn record_commit(&mut self, commit_ts: u64, docs: Vec<u32>) {
        if docs.is_empty() {
            return;
        }
        self.recent_commits
            .entry(commit_ts)
            .or_default()
            .extend(docs);
        while self.recent_commits.len() > MAX_RECENT_COMMITS {
            if let Some((oldest_ts, _)) = self.recent_commits.pop_first() {
                self.min_covered_ts = self.min_covered_ts.max(oldest_ts);
            }
        }
    }
    fn heap_bytes(&self) -> usize {
        let commits: usize = self
            .recent_commits
            .values()
            .map(|docs| 32 + docs.capacity() * std::mem::size_of::<u32>())
            .sum();
        self.index
            .stats()
            .memory_bytes
            .saturating_add(commits)
            .saturating_add(self.build_buffer_bytes)
    }
}

/// One live dynamic JSON path bitmap index managed by the engine.
pub(crate) struct LiveJsonBitmap {
    pub(crate) id: IndexId,
    pub(crate) table: TableId,
    pub(crate) column: ColumnId,
    inner: RwLock<LiveJsonBitmapState>,
    pub(crate) dirty: AtomicBool,
    pub(crate) dropped: AtomicBool,
    pub(crate) last_ts: AtomicU64,
    apply_gen: AtomicU64,
    cached_bytes: AtomicU64,
    updates: AtomicU64,
    pub(crate) persist_lock: Mutex<()>,
}

impl LiveJsonBitmap {
    fn refresh_cached_bytes(&self, state: &LiveJsonBitmapState) -> usize {
        let bytes = state.heap_bytes();
        self.cached_bytes.store(bytes as u64, Ordering::Relaxed);
        bytes
    }

    fn maybe_refresh_cached_bytes(&self, state: &LiveJsonBitmapState) {
        let u = self.updates.fetch_add(1, Ordering::Relaxed);
        if state.index.live_docs().len() <= 2_048 || (u & 255) == 0 {
            self.refresh_cached_bytes(state);
        }
    }
}

/// Registry of all live [`rizzdb_core::IndexKind::JsonBitmap`] indexes on an [`EngineInner`].
pub(crate) struct JsonBitmapStore {
    /// Fast-path count so commits on databases without JSON bitmap indexes take zero locks.
    count: AtomicU64,
    by_index: RwLock<HashMap<IndexId, Arc<LiveJsonBitmap>>>,
    by_table: RwLock<HashMap<TableId, Vec<Arc<LiveJsonBitmap>>>>,
    max_index_bytes: usize,
    max_buffer_bytes: usize,
}

impl Default for JsonBitmapStore {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonBitmapStore {
    pub(crate) fn new() -> Self {
        Self::with_budget(
            usize::try_from(crate::LsmConfig::default().memory_budget).unwrap_or(usize::MAX),
        )
    }

    pub(crate) fn with_budget(memory_budget: usize) -> Self {
        let quarter = (memory_budget / 4).clamp(64 * 1024, 32 * 1024 * 1024);
        Self {
            count: AtomicU64::new(0),
            by_index: RwLock::new(HashMap::new()),
            by_table: RwLock::new(HashMap::new()),
            max_index_bytes: quarter,
            max_buffer_bytes: quarter,
        }
    }

    pub(crate) fn max_index_bytes(&self) -> usize {
        self.max_index_bytes
    }

    /// Exact resident heap estimate across all live JSON bitmap indexes (also refreshing cached
    /// byte estimates). `O(1)` when no JSON bitmap index exists.
    pub(crate) fn memory_bytes(&self) -> usize {
        if self.count.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let map = read(&self.by_index);
        let mut total = 0usize;
        for live in map.values() {
            if live.dropped.load(Ordering::Acquire) {
                continue;
            }
            let state = read(&live.inner);
            total = total.saturating_add(live.refresh_cached_bytes(&state));
        }
        total
    }

    /// Fast `O(indexes)` cached resident byte sum (`0` in `O(1)` when no JSON bitmap index exists).
    pub(crate) fn cached_memory_bytes(&self) -> u64 {
        if self.count.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let map = read(&self.by_index);
        map.values()
            .filter(|live| !live.dropped.load(Ordering::Acquire))
            .map(|live| live.cached_bytes.load(Ordering::Relaxed))
            .fold(0u64, u64::saturating_add)
    }

    fn insert_live(&self, live: Arc<LiveJsonBitmap>) -> Arc<LiveJsonBitmap> {
        let id = live.id;
        let table = live.table;
        {
            let mut map = write(&self.by_index);
            map.insert(id, Arc::clone(&live));
            self.count.store(map.len() as u64, Ordering::Release);
        }
        {
            let mut by_t = write(&self.by_table);
            let list = by_t.entry(table).or_default();
            list.retain(|x| x.id != id);
            list.push(Arc::clone(&live));
        }
        live
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register(
        &self,
        def: &IndexDef,
        column: ColumnId,
        mut index: JsonBitmapIndex,
        dirty: bool,
        ts: Timestamp,
        min_covered_ts: Timestamp,
        has_u64_row_ids: bool,
    ) -> Arc<LiveJsonBitmap> {
        index.set_max_bytes(self.max_index_bytes);
        let init_state = LiveJsonBitmapState::new(index, min_covered_ts.get(), has_u64_row_ids);
        let init_bytes = init_state.heap_bytes() as u64;
        let live = Arc::new(LiveJsonBitmap {
            id: def.id,
            table: def.table,
            column,
            inner: RwLock::new(init_state),
            dirty: AtomicBool::new(dirty),
            dropped: AtomicBool::new(false),
            last_ts: AtomicU64::new(ts.get()),
            apply_gen: AtomicU64::new(0),
            cached_bytes: AtomicU64::new(init_bytes),
            updates: AtomicU64::new(0),
            persist_lock: Mutex::new(()),
        });
        self.insert_live(live)
    }

    /// Registers a newly created JSON bitmap index in `Building` state *before* leaving
    /// `CommitSection`, so concurrent commits are buffered and replayed once the backfill
    /// finishes (mirroring `ADR-0030`).
    pub(crate) fn register_building(
        &self,
        def: &IndexDef,
        column: ColumnId,
        build_ts: Timestamp,
    ) -> Arc<LiveJsonBitmap> {
        let live = Arc::new(LiveJsonBitmap {
            id: def.id,
            table: def.table,
            column,
            inner: RwLock::new(LiveJsonBitmapState::building(
                build_ts.get(),
                self.max_index_bytes,
            )),
            dirty: AtomicBool::new(true),
            dropped: AtomicBool::new(false),
            last_ts: AtomicU64::new(build_ts.get()),
            apply_gen: AtomicU64::new(0),
            cached_bytes: AtomicU64::new(0),
            updates: AtomicU64::new(0),
            persist_lock: Mutex::new(()),
        });
        self.insert_live(live)
    }

    pub(crate) fn get(&self, id: IndexId) -> Option<Arc<LiveJsonBitmap>> {
        read(&self.by_index).get(&id).cloned()
    }

    pub(crate) fn remove_index(&self, id: IndexId, vfs: Option<&dyn Vfs>) {
        let removed = {
            let mut map = write(&self.by_index);
            let r = map.remove(&id);
            self.count.store(map.len() as u64, Ordering::Release);
            r
        };
        if let Some(live) = removed {
            live.dropped.store(true, Ordering::Release);
            let mut by_t = write(&self.by_table);
            if let Some(list) = by_t.get_mut(&live.table) {
                list.retain(|x| x.id != id);
                if list.is_empty() {
                    by_t.remove(&live.table);
                }
            }
        }
        if let Some(vfs) = vfs {
            let name = jbm_filename(id);
            let tmp_name = format!("{name}.tmp");
            let _ = vfs.remove(&name);
            let _ = vfs.remove(&tmp_name);
            let _ = vfs.sync_dir();
        }
    }

    /// Applies committed row mutations to any JSON bitmap indexes on the touched tables.
    ///
    /// Acquires `write(&live.inner)` at most once per affected index per commit so a concurrent
    /// `persist_one` can never observe a torn half-applied commit.
    pub(crate) fn apply_commit(&self, commit: &CommitRecord, images: &[Option<Row>]) {
        if self.count.load(Ordering::Acquire) == 0 || commit.mutations.is_empty() {
            return;
        }
        let by_t = read(&self.by_table);
        if by_t.is_empty() {
            return;
        }
        let mut touched_tables: Vec<TableId> = Vec::new();
        for m in &commit.mutations {
            if by_t.contains_key(&m.table) && !touched_tables.contains(&m.table) {
                touched_tables.push(m.table);
            }
        }
        if touched_tables.is_empty() {
            return;
        }
        let commit_ts = commit.commit_ts.get();
        for table in touched_tables {
            let Some(indexes) = by_t.get(&table) else {
                continue;
            };
            for live in indexes {
                let any_touches = commit
                    .mutations
                    .iter()
                    .filter(|m| m.table == table)
                    .any(|m| match &m.op {
                        MutationOp::Patch { slots, .. } => {
                            slots.iter().any(|(c, _)| *c == live.column)
                        }
                        MutationOp::Put(_) | MutationOp::Delete => true,
                    });
                if !any_touches {
                    continue;
                }
                let mut state = write(&live.inner);
                if state.scan_fallback {
                    continue;
                }
                if state.build_buffer.is_some() {
                    let mut ops = Vec::new();
                    let mut saw_u64 = false;
                    for (m, img) in commit
                        .mutations
                        .iter()
                        .zip(images.iter())
                        .filter(|(m, _)| m.table == table)
                    {
                        let Ok(doc_id) = u32::try_from(m.row_id.sequence) else {
                            saw_u64 = true;
                            continue;
                        };
                        if let MutationOp::Patch { slots, .. } = &m.op
                            && !slots.iter().any(|(c, _)| *c == live.column)
                        {
                            continue;
                        }
                        match &m.op {
                            MutationOp::Delete => ops.push(BufferedJbmOp::Delete(doc_id)),
                            MutationOp::Put(row) => {
                                let json = match row.get(live.column) {
                                    Some(Value::Json(j)) => Some(j.clone()),
                                    _ => None,
                                };
                                ops.push(BufferedJbmOp::Put { doc_id, json });
                            }
                            MutationOp::Patch { .. } => {
                                if let Some(row) = img {
                                    let json = match row.get(live.column) {
                                        Some(Value::Json(j)) => Some(j.clone()),
                                        _ => None,
                                    };
                                    ops.push(BufferedJbmOp::Put { doc_id, json });
                                }
                            }
                        }
                    }
                    if !ops.is_empty() {
                        let added_bytes = jbm_ops_bytes(&ops);
                        let new_bytes = state.build_buffer_bytes.saturating_add(added_bytes);
                        if new_bytes > self.max_buffer_bytes {
                            // Concurrent commit volume during backfill exceeded budget: drop
                            // buffered ops and degrade cleanly to exact snapshot scans.
                            state.build_buffer = None;
                            state.build_buffer_bytes = 0;
                            state.scan_fallback = true;
                            live.refresh_cached_bytes(&state);
                        } else if let Some(buf) = state.build_buffer.as_mut() {
                            buf.push((commit_ts, ops));
                            state.build_buffer_bytes = new_bytes;
                            live.dirty.store(true, Ordering::Release);
                            live.last_ts.fetch_max(commit_ts, Ordering::AcqRel);
                            live.apply_gen.fetch_add(1, Ordering::AcqRel);
                            live.maybe_refresh_cached_bytes(&state);
                        }
                    }
                    if saw_u64 {
                        state.has_u64_row_ids = true;
                    }
                    continue;
                }

                let mut touched_docs = Vec::new();
                for (m, img) in commit
                    .mutations
                    .iter()
                    .zip(images.iter())
                    .filter(|(m, _)| m.table == table)
                {
                    let Ok(doc_id) = u32::try_from(m.row_id.sequence) else {
                        state.has_u64_row_ids = true;
                        continue;
                    };
                    if let MutationOp::Patch { slots, .. } = &m.op
                        && !slots.iter().any(|(c, _)| *c == live.column)
                    {
                        continue;
                    }
                    match &m.op {
                        MutationOp::Delete => {
                            state.index.remove_doc(doc_id);
                        }
                        MutationOp::Put(row) => {
                            let json = match row.get(live.column) {
                                Some(Value::Json(j)) => Some(j),
                                _ => None,
                            };
                            state.index.insert_doc_json(doc_id, json);
                        }
                        MutationOp::Patch { .. } => {
                            if let Some(row) = img {
                                let json = match row.get(live.column) {
                                    Some(Value::Json(j)) => Some(j),
                                    _ => None,
                                };
                                state.index.insert_doc_json(doc_id, json);
                            }
                        }
                    }
                    touched_docs.push(doc_id);
                }
                if !touched_docs.is_empty() {
                    state.record_commit(commit_ts, touched_docs);
                    live.dirty.store(true, Ordering::Release);
                    live.last_ts.fetch_max(commit_ts, Ordering::AcqRel);
                    live.apply_gen.fetch_add(1, Ordering::AcqRel);
                    live.maybe_refresh_cached_bytes(&state);
                }
            }
        }
    }

    /// Atomically persists a single [`LiveJsonBitmap`] to `jbm-{id:08}.jbm` via `vfs` using a
    /// streaming single-pass write outside the index lock, after ensuring WAL durability up to
    /// the stamped timestamp.
    pub(crate) fn persist_one(
        live: &LiveJsonBitmap,
        vfs: &dyn Vfs,
        through_ts: Timestamp,
        make_durable: impl Fn(Timestamp) -> Result<()>,
    ) -> Result<()> {
        let _persist_guard = lock(&live.persist_lock);
        if live.dropped.load(Ordering::Acquire) {
            return Ok(());
        }
        // Snapshot the bounded index and capture `(snap_ts, snap_gen)` under a brief read lock,
        // then release the lock before WAL sync, streaming serialization, and disk I/O so
        // concurrent commits never stall.
        let (snap, snap_ts, snap_gen) = {
            let state = read(&live.inner);
            if state.uses_scan_fallback() {
                return Ok(());
            }
            (
                state.index.clone(),
                live.last_ts.load(Ordering::Acquire),
                live.apply_gen.load(Ordering::Acquire),
            )
        };
        let ts = through_ts.get().max(snap_ts);
        make_durable(Timestamp::new(ts))?;
        if live.dropped.load(Ordering::Acquire) {
            return Ok(());
        }

        let final_name = jbm_filename(live.id);
        let tmp_name = format!("{final_name}.tmp");
        let _ = vfs.remove(&tmp_name);
        {
            let mut f = vfs.create(&tmp_name)?;
            snap.write_with_ts(ts, |chunk| f.append(chunk))?;
            f.sync()?;
        }
        drop(snap);
        if live.dropped.load(Ordering::Acquire) {
            let _ = vfs.remove(&tmp_name);
            return Ok(());
        }
        vfs.rename(&tmp_name, &final_name)?;
        vfs.sync_dir()?;
        if live.dropped.load(Ordering::Acquire) {
            let _ = vfs.remove(&final_name);
            let _ = vfs.sync_dir();
            return Ok(());
        }
        let state = write(&live.inner);
        if !live.dropped.load(Ordering::Acquire)
            && !state.uses_scan_fallback()
            && live.apply_gen.load(Ordering::Acquire) == snap_gen
        {
            live.dirty.store(false, Ordering::Release);
            live.last_ts.fetch_max(ts, Ordering::AcqRel);
        }
        Ok(())
    }

    /// Persists all dirty (or behind-`through_ts`) JSON bitmap indexes to disk (called on
    /// `checkpoint()` and `close()`).
    pub(crate) fn persist_dirty(
        &self,
        vfs: &dyn Vfs,
        through_ts: Timestamp,
        make_durable: impl Fn(Timestamp) -> Result<()>,
    ) -> Result<()> {
        if self.count.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let all: Vec<Arc<LiveJsonBitmap>> = read(&self.by_index).values().cloned().collect();
        for live in all {
            if live.dropped.load(Ordering::Acquire) {
                continue;
            }
            if live.dirty.load(Ordering::Acquire)
                || live.last_ts.load(Ordering::Acquire) < through_ts.get()
            {
                Self::persist_one(&live, vfs, through_ts, &make_durable)?;
            }
        }
        Ok(())
    }
}

fn build_json_bitmap_from_groups(
    groups: &[(std::sync::Arc<rizzdb_lsm::RunHandle>, usize)],
    slot_u16: u16,
    max_index_bytes: usize,
) -> Result<JsonBitmapIndex> {
    let mut idx = JsonBitmapIndex::new().with_max_bytes(max_index_bytes);
    let mut doc_ids: Vec<u32> = Vec::new();
    let mut non_null_buf: Vec<u32> = Vec::new();
    for (run, g_idx) in groups {
        let g = &run.groups()[*g_idx];
        crate::lsm::clean_group_doc_ids(run, *g_idx, g, &mut doc_ids)?;
        if doc_ids.is_empty() {
            continue;
        }
        idx.add_live_docs(&doc_ids);
        let chunk = run.chunk_for_scan(*g_idx, rizzdb_lsm::group::ChunkId::Slot(slot_u16))?;
        let vc = chunk.slot();
        if let Some((subcols, residual)) = vc.shredded_parts() {
            let non_null_ids: &[u32] = if vc.has_nulls() {
                non_null_buf.clear();
                for (i, &id) in doc_ids.iter().enumerate() {
                    if vc.is_valid(i) {
                        non_null_buf.push(id);
                    }
                }
                &non_null_buf
            } else {
                &doc_ids
            };
            for sc in subcols {
                let col =
                    sc.chunk
                        .decode_all_column()
                        .map_err(|reason| Error::StorageCorrupted {
                            file: run.name().to_owned(),
                            offset: 0,
                            reason,
                        })?;
                idx.insert_shredded_column(sc.path, &col, non_null_ids);
            }
            if let Some(res_vc) = residual {
                let res_col =
                    res_vc
                        .decode_all_column()
                        .map_err(|reason| Error::StorageCorrupted {
                            file: run.name().to_owned(),
                            offset: 0,
                            reason,
                        })?;
                if let rizzdb_core::ColumnVec::Json(v) = res_col.data() {
                    for ((j_val, &valid), &id) in v
                        .iter()
                        .zip(res_col.validity().iter())
                        .zip(non_null_ids.iter())
                    {
                        if valid {
                            idx.insert_residual_json(id, j_val);
                        }
                    }
                }
            }
        } else {
            let col = vc
                .decode_all_column()
                .map_err(|reason| Error::StorageCorrupted {
                    file: run.name().to_owned(),
                    offset: 0,
                    reason,
                })?;
            if let rizzdb_core::ColumnVec::Json(v) = col.data() {
                for ((j_val, &valid), &id) in
                    v.iter().zip(col.validity().iter()).zip(doc_ids.iter())
                {
                    if valid {
                        idx.insert_residual_json(id, j_val);
                    }
                }
            }
        }
    }
    Ok(idx)
}

impl EngineInner {
    fn build_json_bitmap_from_table(
        &self,
        id: IndexId,
        table: TableId,
        column: ColumnId,
        ts: Timestamp,
    ) -> Result<(JsonBitmapIndex, bool)> {
        let cat = self.catalog_snapshot();
        let version = cat.catalog.catalog_version_at(ts);
        let table_def = cat.catalog.table_def(version, table)?.clone();
        let tbl = cat
            .tables
            .get(&table)
            .ok_or(Error::UnknownTable { table })?
            .clone();
        let reader = tbl.reader.clone();
        drop(cat);

        let max_index_bytes = self.json_bitmaps.max_index_bytes();
        let slot = column.index();
        if let Some(lsm) = tbl.storage()
            && let Some(runs) = lsm.clean_column_runs_at(ts, &[slot])
            && let Ok(slot_u16) = u16::try_from(slot)
            && runs
                .iter()
                .all(|r| r.groups().iter().all(|g| g.last_seq <= u64::from(u32::MAX)))
        {
            let mut all_groups: Vec<(std::sync::Arc<rizzdb_lsm::RunHandle>, usize)> = Vec::new();
            for run in runs {
                for g_idx in 0..run.groups().len() {
                    all_groups.push((std::sync::Arc::clone(&run), g_idx));
                }
            }
            let executor = self.tasks.executor.as_deref();
            let workers = executor.map_or(0, crate::Executor::concurrent_workers);
            if workers >= 1 && all_groups.len() >= 4 {
                let num_shards = (1 + workers).min(4).min(all_groups.len() / 2);
                let total = all_groups.len();
                let mut tasks = Vec::with_capacity(num_shards);
                for s in 0..num_shards {
                    let start = (s * total) / num_shards;
                    let end = ((s + 1) * total) / num_shards;
                    let slice = all_groups[start..end].to_vec();
                    tasks.push(move || {
                        build_json_bitmap_from_groups(&slice, slot_u16, max_index_bytes)
                    });
                }
                let shards =
                    crate::executor::run_parallel(executor, crate::TaskName::Build(id), tasks)?;
                let mut iter = shards.into_iter();
                let mut merged = iter
                    .next()
                    .unwrap_or_else(|| JsonBitmapIndex::new().with_max_bytes(max_index_bytes));
                for shard in iter {
                    merged.merge_disjoint(shard);
                }
                return Ok((merged, false));
            }
            return Ok((
                build_json_bitmap_from_groups(&all_groups, slot_u16, max_index_bytes)?,
                false,
            ));
        }

        let mut idx = JsonBitmapIndex::new().with_max_bytes(max_index_bytes);
        let mut saw_u64 = false;
        let cols = [column];
        let mut cursor = reader.scan(
            ts,
            RowIdRange::all(),
            Projection::Columns {
                def: &table_def,
                columns: &cols,
            },
            &[],
        )?;
        loop {
            let chunk = cursor.next_chunk(4_096)?;
            let batch = chunk
                .fetched
                .into_batch()
                .expect("a projected read gives a batch");
            let col = &batch.columns[0];
            let validity = col.validity();
            match col.data() {
                rizzdb_core::ColumnVec::Json(v) => {
                    for (j, row_id) in batch.row_ids.iter().enumerate() {
                        if let Ok(doc_id) = u32::try_from(row_id.sequence) {
                            let json = validity[j].then_some(&v[j]);
                            idx.insert_doc_json(doc_id, json);
                        } else {
                            saw_u64 = true;
                        }
                    }
                }
                _ => {
                    for row_id in &batch.row_ids {
                        if let Ok(doc_id) = u32::try_from(row_id.sequence) {
                            idx.insert_doc_json(doc_id, None);
                        } else {
                            saw_u64 = true;
                        }
                    }
                }
            }
            if !chunk.more {
                break;
            }
        }
        Ok((idx, saw_u64))
    }

    /// Called on `Engine::open()`: sweeps orphaned `jbm-*.jbm` / `jbm-*.jbm.tmp` files not
    /// belonging to a live JSON bitmap index in the recovered catalog, then loads every live
    /// [`rizzdb_core::IndexKind::JsonBitmap`] index directly from its persisted `jbm-{id:08}.jbm`
    /// file if present, CRC-valid, and `persisted_ts == visible_ts`; otherwise rebuilds it from
    /// the recovered table and persists it.
    pub(crate) fn load_or_rebuild_json_bitmaps(&self, dir_entries: &[String]) -> Result<()> {
        let cat = self.catalog_snapshot();
        let latest = cat.catalog.latest_catalog_version();
        let visible_ts = self.visible_ts();
        let mut defs: Vec<IndexDef> = Vec::new();
        for entry in &cat.catalog.indexes {
            if entry.def.is_json_bitmap()
                && !cat.catalog.index_dropped(latest, entry.def.id)
                && cat.catalog.table_def(latest, entry.def.table).is_ok()
            {
                defs.push(entry.def.clone());
            }
        }
        drop(cat);

        // Sweep orphan `.jbm` and `.jbm.tmp` files left behind by a crash during CREATE/DROP
        // using the directory listing already captured by recovery.
        let live_names: HashSet<String> = defs.iter().map(|d| jbm_filename(d.id)).collect();
        let mut removed_any = false;
        for name in dir_entries {
            let is_jbm_artifact =
                name.starts_with("jbm-") && (name.ends_with(".jbm") || name.ends_with(".jbm.tmp"));
            if is_jbm_artifact && !live_names.contains(name) {
                self.vfs.remove(name)?;
                removed_any = true;
            }
        }
        if removed_any {
            self.vfs.sync_dir()?;
        }

        for def in defs {
            let Some(col) = def.json_bitmap_column() else {
                continue;
            };
            let file_name = jbm_filename(def.id);
            let loaded = if self.vfs.exists(&file_name).unwrap_or(false) {
                // Exact equality `persisted_ts == visible_ts` rejects both stale sidecars and
                // future/uncommitted sidecars from a crash before WAL durability.
                const MAX_JBM_FILE_LEN: usize = 256 * 1024 * 1024;
                self.vfs
                    .open_read(&file_name)
                    .ok()
                    .and_then(|rf| {
                        let len = usize::try_from(rf.len().ok()?).ok()?;
                        if len > MAX_JBM_FILE_LEN {
                            return None;
                        }
                        rf.read_at(0, len).ok()
                    })
                    .and_then(|bytes| JsonBitmapIndex::decode_with_ts(&bytes).ok())
                    .filter(|(persisted_ts, _)| *persisted_ts == visible_ts.get())
            } else {
                None
            };

            if let Some((persisted_ts, idx)) = loaded {
                let has_u64 = self.committer_section().is_some_and(|s| {
                    s.durable
                        .meta()
                        .tables
                        .get(&def.table)
                        .is_some_and(|t| t.next_sequence > u64::from(u32::MAX) + 1)
                });
                self.json_bitmaps.register(
                    &def,
                    col,
                    idx,
                    false,
                    Timestamp::new(persisted_ts),
                    visible_ts,
                    has_u64,
                );
            } else {
                let (idx, saw_u64) =
                    self.build_json_bitmap_from_table(def.id, def.table, col, visible_ts)?;
                let live = self
                    .json_bitmaps
                    .register(&def, col, idx, true, visible_ts, visible_ts, saw_u64);
                JsonBitmapStore::persist_one(&live, self.vfs.as_ref(), visible_ts, |t| {
                    self.lsm_env.make_durable(t)
                })?;
            }
        }
        self.reconcile_memory_budget();
        Ok(())
    }

    /// Commits `CREATE INDEX ... USING BITMAP (json_col)`, pins `commit_ts` and registers a
    /// `Building` commit buffer *before* dropping `CommitSection`, builds the dynamic JSON path
    /// bitmap index over existing rows at `commit_ts`, replays all concurrent commits that landed
    /// during the scan, and persists `jbm-{id:08}.jbm` to disk.
    pub(crate) fn create_json_bitmap_index_inner(
        &self,
        name: &str,
        table: TableId,
        column: ColumnId,
    ) -> Result<(IndexId, Timestamp)> {
        let mut section = self.ddl_section()?;
        let commit_ts = section.durable.meta().visible_ts.next();
        let (def, version) =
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
                (def, latest.next())
            };

        let create = Record::Catalog(CatalogRecord {
            commit_ts,
            catalog_version: version,
            change: CatalogChange::CreateIndex(def.clone()),
        });
        self.ddl_append(&mut section, &create, "create_json_bitmap_index")?;
        section.push_history(&create);
        let _poison = crate::PoisonOnUnwind(&self.poisoned);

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
        // Pin `commit_ts` and register the `Building` buffer while still holding `CommitSection`
        // so GC cannot prune `commit_ts` and no concurrent commit can slip past the backfill.
        let pin = SnapshotRegistry::pin_current(
            &self.snapshots.registry,
            &self.commit.visible_ts,
            PinKind::Maintenance(MaintenancePurpose::Build),
            &*self.config.clock,
        );
        debug_assert_eq!(pin.ts(), commit_ts, "published under CommitSection");
        let live = self.json_bitmaps.register_building(&def, column, commit_ts);
        drop(section);
        drop(previous);

        // Catalog DDL is already durably committed in WAL and published at `commit_ts`;
        // post-commit backfill degrades to `scan_fallback` on transient read error rather than
        // returning a definite error to the caller.
        let _ = self.finish_staged_jbm_build(def.id, table, column, commit_ts, &live);
        drop(pin);
        Ok((def.id, commit_ts))
    }

    /// Runs the post-section JSON-bitmap backfill, buffered-commit catch-up, and persistence for a
    /// newly registered `Building` JSON-bitmap index (`ADR-0060`).
    pub(crate) fn finish_staged_jbm_build(
        &self,
        index_id: IndexId,
        table: TableId,
        column: ColumnId,
        commit_ts: Timestamp,
        live: &Arc<LiveJsonBitmap>,
    ) -> Result<()> {
        let Ok(_gate) = self.close.enter() else {
            return Ok(());
        };
        let built = self.build_json_bitmap_from_table(index_id, table, column, commit_ts);
        let (idx, saw_u64) = match built {
            Ok(v) => v,
            Err(e) => {
                let mut state = write(&live.inner);
                state.build_buffer = None;
                state.build_buffer_bytes = 0;
                state.scan_fallback = true;
                live.refresh_cached_bytes(&state);
                drop(state);
                self.reconcile_memory_budget();
                return Err(e);
            }
        };

        {
            let mut state = write(&live.inner);
            if live.dropped.load(Ordering::Acquire) || state.scan_fallback {
                return Ok(());
            }
            state.index = idx;
            state.has_u64_row_ids |= saw_u64;
            let buffered = state.build_buffer.take().unwrap_or_default();
            state.build_buffer_bytes = 0;
            for (op_ts, ops) in buffered {
                if op_ts <= commit_ts.get() {
                    continue;
                }
                let mut touched_docs = Vec::with_capacity(ops.len());
                for op in ops {
                    match op {
                        BufferedJbmOp::Delete(doc_id) => {
                            state.index.remove_doc(doc_id);
                            touched_docs.push(doc_id);
                        }
                        BufferedJbmOp::Put { doc_id, json } => {
                            state.index.insert_doc_json(doc_id, json.as_ref());
                            touched_docs.push(doc_id);
                        }
                    }
                }
                if !touched_docs.is_empty() {
                    state.record_commit(op_ts, touched_docs);
                }
            }
            live.dirty.store(true, Ordering::Release);
            live.apply_gen.fetch_add(1, Ordering::AcqRel);
            live.refresh_cached_bytes(&state);
        }

        if !live.dropped.load(Ordering::Acquire) {
            // The live index is already consistent in memory and the catalog DDL is durable in the
            // WAL; treat optional disk-cache write as best-effort so an I/O error leaves
            // `live.dirty = true` for the next checkpoint/close instead of evicting the live index.
            let _ = JsonBitmapStore::persist_one(live, self.vfs.as_ref(), self.visible_ts(), |t| {
                self.lsm_env.make_durable(t)
            });
        }
        self.reconcile_memory_budget();
        Ok(())
    }
}

impl Engine {
    /// Creates an engine-managed persistent [`rizzdb_core::IndexKind::JsonBitmap`] index over a `Json` column
    /// (`ADR-0049`).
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

    /// Returns statistics (`doc_count`, `path_count`, `value_count`, `memory_bytes`) for a live
    /// dynamic JSON path bitmap index.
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
        let state = read(&live.inner);
        Ok(state.index.stats())
    }
}

fn eval_json_scalar(val: &Value, path: &str) -> Option<Value> {
    let Value::Json(j) = val else {
        return None;
    };
    json_extract_scalar(j, path).ok().flatten()
}

fn match_json_values_row(val: &Value, path: &str, values: &[Value]) -> bool {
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
    /// Collects own-write `(doc_id_bm, has_u64_row_ids, Option<Value>)` entries for `(table, column)`.
    fn own_json_writes(
        &self,
        table: TableId,
        column: ColumnId,
    ) -> (RoaringBitmap, bool, HashMap<u32, Option<Value>>) {
        let mut bm = RoaringBitmap::new();
        let mut has_u64 = false;
        let mut map = HashMap::new();
        for ((_, id), op) in self
            .writes
            .range((table, RowId::new(0))..)
            .take_while(|((t, _), _)| *t == table)
        {
            if let Ok(doc_id) = u32::try_from(id.sequence) {
                bm.insert(doc_id);
                let val = match op {
                    WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                        Some(
                            row.values()
                                .get(column.index())
                                .cloned()
                                .unwrap_or(Value::Null),
                        )
                    }
                    WriteOp::Delete(..) => None,
                };
                map.insert(doc_id, val);
            } else {
                has_u64 = true;
            }
        }
        (bm, has_u64, map)
    }

    /// Evaluates a conjunction of [`JsonBitmapPred`]s on `index` at the transaction's snapshot
    /// with uncommitted writes overlaid, returning exact matching [`Candidates`] (`ADR-0049`).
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
            let (own_bm, own_has_u64, own_map) = self.own_json_writes(table, col);
            if own_has_u64 {
                return Err(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                });
            }
            let (mut hits, uncertain, dirty) = {
                let state = read(&live.inner);
                if state.uses_scan_fallback() || state.has_u64_row_ids {
                    return Err(Error::NotCovered {
                        table,
                        requested: read_ts,
                        coverage: None,
                    });
                }
                let Some(dirty) = state.dirty_after(read_ts.get()) else {
                    return Err(Error::NotCovered {
                        table,
                        requested: read_ts,
                        coverage: None,
                    });
                };
                let mut unc = RoaringBitmap::new();
                let mut acc: Option<RoaringBitmap> = None;
                for pred in preds {
                    let (h, u) = match pred {
                        JsonBitmapPred::Values { path, values } => {
                            state.index.match_values(path, values)
                        }
                        JsonBitmapPred::Range {
                            path,
                            target_type,
                            range,
                        } => state.index.match_range(path, *target_type, range),
                    };
                    unc |= u;
                    acc = Some(match acc {
                        Some(prev) => prev & h,
                        None => h,
                    });
                }
                let hits = acc.unwrap_or_else(|| state.index.live_docs().clone());
                (hits, unc, dirty)
            };

            let mut recheck = dirty;
            recheck |= &own_bm;
            recheck |= &uncertain;

            if !recheck.is_empty() {
                hits -= &recheck;
                let to_fetch: Vec<RowId> = (&recheck - &own_bm)
                    .iter()
                    .map(|d| RowId::new(u64::from(d)))
                    .collect();
                if !to_fetch.is_empty() {
                    let table_def = self.table_def_unguarded(table)?;
                    let authority = self.reader_of(table);
                    let batch = authority
                        .multi_get(
                            read_ts,
                            &to_fetch,
                            Projection::Columns {
                                def: &table_def,
                                columns: &[col],
                            },
                        )?
                        .into_batch()
                        .expect("projected multi_get");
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
                        if ok && let Ok(d) = u32::try_from(row_id.sequence) {
                            hits.insert(d);
                        }
                    }
                }
                for (doc_id, opt_val) in own_map {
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
                        hits.insert(doc_id);
                    }
                }
            }

            Ok(Candidates::from_u32(&hits))
        })
    }

    /// Computes exact disjunctive JSON path facet counts and total matched rows over `index`
    /// restricted to optional scalar `base` rows (`ADR-0049`).
    ///
    /// Returns `(matched, json_columns, rows_fetched)` at the transaction's snapshot with
    /// uncommitted writes overlaid.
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
            let (own_bm, own_has_u64, own_map) = self.own_json_writes(table, col);
            if own_has_u64 {
                return Err(Error::NotCovered {
                    table,
                    requested: read_ts,
                    coverage: None,
                });
            }
            let base_u32 = base.map(Candidates::to_u32);
            let not_u32 = base_not.map(Candidates::to_u32);

            let (mut matched, mut count_maps, recheck) = {
                let state = read(&live.inner);
                if state.uses_scan_fallback() || state.has_u64_row_ids {
                    return Err(Error::NotCovered {
                        table,
                        requested: read_ts,
                        coverage: None,
                    });
                }
                let Some(dirty) = state.dirty_after(read_ts.get()) else {
                    return Err(Error::NotCovered {
                        table,
                        requested: read_ts,
                        coverage: None,
                    });
                };
                let mut uncertain = RoaringBitmap::new();
                let mut range_bms: Vec<RoaringBitmap> = Vec::with_capacity(ranges.len());
                for (path, ty, range) in ranges {
                    let (h, u) = state.index.match_range(path, *ty, range);
                    uncertain |= u;
                    range_bms.push(h);
                }
                let mut sel_bms: Vec<RoaringBitmap> = Vec::with_capacity(selections.len());
                for (path, values) in selections {
                    let (h, u) = state.index.match_values(path, values);
                    uncertain |= u;
                    sel_bms.push(h);
                }
                let mut live_or_base = match &base_u32 {
                    Some(b) => b.clone(),
                    None => state.index.live_docs().clone(),
                };
                if let Some(not) = &not_u32 {
                    live_or_base -= not;
                }
                // Also capture any overflow docs for counted paths up front.
                for path in counts {
                    let (_, u) = state.index.count_path(path, &live_or_base);
                    uncertain |= u;
                }

                let mut recheck = dirty;
                recheck |= &own_bm;
                recheck |= &uncertain;
                if let Some(b) = &base_u32 {
                    recheck &= b;
                }
                if let Some(not) = &not_u32 {
                    recheck -= not;
                }

                let mut clean_base = live_or_base;
                clean_base -= &recheck;
                for rbm in &range_bms {
                    clean_base &= rbm;
                }

                let mut all_matched = clean_base.clone();
                for sbm in &sel_bms {
                    all_matched &= sbm;
                }
                let matched = usize::try_from(all_matched.len()).unwrap_or(usize::MAX);

                let mut count_maps: Vec<BTreeMap<Value, usize>> = Vec::with_capacity(counts.len());
                for path in counts {
                    let norm = path.strip_prefix("$.").unwrap_or(path);
                    let mut path_base = clean_base.clone();
                    for ((sel_path, _), sbm) in selections.iter().zip(&sel_bms) {
                        let sel_norm = sel_path.strip_prefix("$.").unwrap_or(sel_path);
                        if sel_norm != norm {
                            path_base &= sbm;
                        }
                    }
                    let (entries, _) = state.index.count_path(path, &path_base);
                    let mut m = BTreeMap::new();
                    for (v, n) in entries {
                        m.insert(v, n);
                    }
                    count_maps.push(m);
                }
                (matched, count_maps, recheck)
            };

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

                let to_fetch: Vec<RowId> = (&recheck - &own_bm)
                    .iter()
                    .map(|d| RowId::new(u64::from(d)))
                    .collect();
                if !to_fetch.is_empty() {
                    let table_def = self.table_def_unguarded(table)?;
                    let authority = self.reader_of(table);
                    let batch = authority
                        .multi_get(
                            read_ts,
                            &to_fetch,
                            Projection::Columns {
                                def: &table_def,
                                columns: &[col],
                            },
                        )?
                        .into_batch()
                        .expect("projected multi_get");
                    rows_fetched = batch.row_ids.len();
                    for r in 0..batch.row_ids.len() {
                        let val = batch.columns[0].get(r);
                        eval_row(&val);
                    }
                }
                for (doc_id, opt_val) in own_map {
                    if !recheck.contains(doc_id) {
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
