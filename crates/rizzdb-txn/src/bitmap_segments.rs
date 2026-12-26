//! Bitmap & facet [`SegmentFamily`] adapter over [`SegmentedIndexStore`] (`ADR-0107`, `ADR-0083`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rizzdb_core::{
    BitmapColumn, Column, ColumnId, ColumnVec, Error, IndexDef, IndexKind, Result, Row, RowId,
    TableDef, Timestamp, Value,
};
use rizzdb_index::pbitmap::Candidates;
use rizzdb_index::segment::bitmap::{
    BitmapSegmentExpect, BitmapSegmentReader, BitmapSegmentWriter, Polarity, PositionHeader,
};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::delta::{BitmapDelta, BitmapRowChange};
use rizzdb_index::segment::eval::BitmapSnapshot;
use rizzdb_index::segment::merge::{flush_delta_to_segment, merge_bitmap_segments};
use rizzdb_log::Vfs;
use rizzdb_log::checkpoint::RetireQueue;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};

use crate::Executor;
use crate::seg_store::{
    BuildContext, CapturedSegmentIndex, LiveSegmentIndex, PreparedSegCommit, RecoveredSegLive,
    SegmentFamily, SegmentedIndexStore, StagedSegmentCheckpoint, TempSegSpill,
    alloc_segment_file_id, remove_seg_file,
};
use crate::table::{LsmStorage, RowIdRange, TableReader};
use crate::txn::WriteOp;

pub(crate) use crate::seg_store::{
    BlockCacheAdapter, DEFAULT_MAX_DELTA_BYTES, MIN_MAX_DELTA_BYTES,
};

/// Per-position atomic metrics for a live segmented bitmap index.
#[derive(Default)]
// mem-bounded: O(connections), O(workers), or O(catalog) bounded runtime state
pub(crate) struct BitmapMetrics {
    /// Per-position count of row mutations applied to this index's dirty sets.
    pub(crate) dirty_inserts: Vec<AtomicU64>,
    /// Per-position count of full-row updates skipped because the indexed value did not change.
    pub(crate) unchanged_skips: Vec<AtomicU64>,
}

/// [`SegmentFamily`] implementation for `IndexKind::Bitmap` (`ADR-0107`).
#[derive(Debug)]
pub(crate) struct BitmapFamily;

pub(crate) type BitmapSegmentStore = SegmentedIndexStore<BitmapFamily>;
pub(crate) type LiveBitmapIndex = LiveSegmentIndex<BitmapFamily>;
pub(crate) type PreparedBitmapCommit = PreparedSegCommit<BitmapFamily>;
pub(crate) type CapturedBitmapIndex = CapturedSegmentIndex<BitmapFamily>;
pub(crate) type StagedBitmapCheckpoint = StagedSegmentCheckpoint<BitmapFamily>;
pub(crate) type RecoveredBitmapLive = RecoveredSegLive<BitmapFamily>;

impl BitmapSegmentStore {
    /// Creates an empty bitmap store backed by `BlockCache` + shared `FilePool` (`ADR-0106`).
    pub(crate) fn new_with_block_cache(
        cache: Arc<rizzdb_lsm::BlockCache>,
        file_pool: Arc<rizzdb_log::FilePool>,
        memory: Arc<rizzdb_core::MemoryManager>,
        memtable_bytes: u64,
        memory_slot: rizzdb_core::MemorySlot,
    ) -> Self {
        let max_delta_bytes =
            (memtable_bytes / 2).clamp(MIN_MAX_DELTA_BYTES, DEFAULT_MAX_DELTA_BYTES);
        SegmentedIndexStore::new(
            Arc::new(BlockCacheAdapter::new(cache, file_pool, memory)),
            max_delta_bytes,
            memory_slot,
        )
    }
}

/// Extracts bitmap position codes for every position of `def` from `row`.
pub(crate) fn extract_bitmap_codes(def: &IndexDef, table: &TableDef, row: &Row) -> Vec<Value> {
    def.bitmap_positions()
        .iter()
        .map(|p| p.code_of(row.slot(table, p.column)))
        .collect()
}

impl SegmentFamily for BitmapFamily {
    const FAMILY: IndexSegmentFamily = IndexSegmentFamily::Bitmap;
    const INSTALL_ERR_PROBE: &'static str = "bitmap_segments.install_edit_retire_queue";

    type Spec = Vec<PositionHeader>;
    type Delta = BitmapDelta;
    type Reader = BitmapSegmentReader;
    type Snapshot = BitmapSnapshot;
    type RowChange = BitmapRowChange;
    type ChangeMeta = Vec<u64>;
    type PrebuiltMeta = (Vec<u64>, Vec<u64>);
    type Metrics = BitmapMetrics;

    fn empty_delta(spec: &Self::Spec) -> Self::Delta {
        BitmapDelta::empty(spec.len())
    }

    fn delta_is_empty(delta: &Self::Delta) -> bool {
        delta.is_empty()
    }

    fn delta_approx_bytes(delta: &Self::Delta) -> u64 {
        delta.approx_bytes()
    }

    fn delta_min_ts(delta: &Self::Delta) -> Option<Timestamp> {
        delta.min_ts
    }

    fn delta_max_ts(delta: &Self::Delta) -> Timestamp {
        delta.max_ts
    }

    fn delta_can_flush_as_base(delta: &Self::Delta) -> bool {
        delta.live_del.is_empty() && delta.positions.iter().all(|p| p.del.is_empty())
    }

    fn delta_apply_batch(
        delta: &mut Self::Delta,
        commit_ts: Timestamp,
        changes: &[Self::RowChange],
    ) {
        delta.apply_batch(commit_ts, changes);
    }

    fn delta_prune_horizon(delta: &mut Self::Delta, horizon: Timestamp) -> bool {
        let mut changed = false;
        for pos in &mut delta.positions {
            let old_ts: Vec<Timestamp> = pos
                .dirty_by_ts
                .range(..=horizon)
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
            delta.approx_bytes = delta.recompute_approx_bytes();
        }
        changed
    }

    fn new_metrics(spec: &Self::Spec) -> Self::Metrics {
        let n = spec.len();
        BitmapMetrics {
            dirty_inserts: (0..n).map(|_| AtomicU64::new(0)).collect(),
            unchanged_skips: (0..n).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    fn record_batch_metrics(
        metrics: &Self::Metrics,
        spec: &Self::Spec,
        changes: &[Self::RowChange],
        skips: &Self::ChangeMeta,
    ) {
        for (p_idx, &s) in skips.iter().enumerate() {
            if s > 0
                && let Some(c) = metrics.unchanged_skips.get(p_idx)
            {
                c.fetch_add(s, Ordering::Relaxed);
            }
        }
        for ch in changes {
            for p_idx in 0..spec.len() {
                let old_v = ch.old_codes.as_ref().map(|v| &v[p_idx]);
                let new_v = ch.new_codes.as_ref().map(|v| &v[p_idx]);
                if old_v != new_v {
                    metrics.dirty_inserts[p_idx].fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    fn record_prebuilt_metrics(
        metrics: &Self::Metrics,
        (skips, dirty_inserts): &Self::PrebuiltMeta,
    ) {
        for (p_idx, &s) in skips.iter().enumerate() {
            if s > 0
                && let Some(c) = metrics.unchanged_skips.get(p_idx)
            {
                c.fetch_add(s, Ordering::Relaxed);
            }
        }
        for (p_idx, &d) in dirty_inserts.iter().enumerate() {
            if d > 0
                && let Some(c) = metrics.dirty_inserts.get(p_idx)
            {
                c.fetch_add(d, Ordering::Relaxed);
            }
        }
    }

    fn make_snapshot(
        def: &IndexDef,
        spec: &Self::Spec,
        base: Option<Arc<Self::Reader>>,
        deltas: Vec<Arc<Self::Reader>>,
        frozen: Vec<Arc<Self::Delta>>,
        active: Self::Delta,
        lower: Timestamp,
        upper: Timestamp,
    ) -> Self::Snapshot {
        BitmapSnapshot {
            index: def.id,
            table: def.table,
            positions: spec.clone(),
            base,
            deltas,
            frozen,
            active,
            lower,
            upper,
        }
    }

    fn reader_file_id(reader: &Self::Reader) -> FileId {
        reader.file_ref().id
    }

    fn reader_segment_ref(reader: &Self::Reader) -> IndexSegmentRef {
        reader.segment_ref()
    }

    fn reader_lower_ts(reader: &Self::Reader) -> Timestamp {
        reader.meta().lower_ts
    }

    fn reader_min_ts(reader: &Self::Reader) -> Timestamp {
        reader.meta().min_ts
    }

    fn reader_defer_retire(reader: &Self::Reader, queue: RetireQueue) {
        reader.defer_retire(queue);
    }

    fn open_reader(
        vfs: &dyn Vfs,
        def: &IndexDef,
        spec: &Self::Spec,
        seg_ref: &IndexSegmentRef,
        cache: Arc<dyn SegmentCache>,
    ) -> Result<Self::Reader> {
        let expect = BitmapSegmentExpect {
            def: def.clone(),
            positions: spec.clone(),
        };
        BitmapSegmentReader::open(vfs, seg_ref, &expect, cache)
    }

    fn open_reader_uncached(
        vfs: &dyn Vfs,
        def: &IndexDef,
        spec: &Self::Spec,
        seg_ref: &IndexSegmentRef,
        memory: Arc<rizzdb_core::MemoryManager>,
    ) -> Result<Self::Reader> {
        let expect = BitmapSegmentExpect {
            def: def.clone(),
            positions: spec.clone(),
        };
        BitmapSegmentReader::open_uncached(vfs, seg_ref, &expect, memory)
    }

    fn flush_delta(
        vfs: &dyn Vfs,
        file_id: FileId,
        def: &IndexDef,
        spec: &Self::Spec,
        delta: &Self::Delta,
        as_base: bool,
        prev_lower: Timestamp,
        version_horizon: Timestamp,
    ) -> Result<IndexSegmentRef> {
        flush_delta_to_segment(
            vfs,
            file_id,
            def.id,
            def.table,
            spec.clone(),
            delta,
            as_base,
            prev_lower,
            version_horizon,
        )
    }

    fn merge_segments(
        vfs: &dyn Vfs,
        file_id: FileId,
        def: &IndexDef,
        spec: &Self::Spec,
        base: Option<&Self::Reader>,
        deltas: &[Arc<Self::Reader>],
        as_base: bool,
        version_horizon: Timestamp,
    ) -> Result<(IndexSegmentRef, Timestamp)> {
        merge_bitmap_segments(
            vfs,
            file_id,
            def.id,
            def.table,
            spec.clone(),
            base,
            deltas,
            as_base,
            version_horizon,
        )
    }

    fn spec_from_def(def: &IndexDef, table_def: &TableDef) -> Option<Self::Spec> {
        if matches!(def.kind, IndexKind::Bitmap { .. }) {
            Some(PositionHeader::positions_of(def, table_def))
        } else {
            None
        }
    }

    fn indexed_columns(def: &IndexDef, _spec: &Self::Spec) -> Vec<ColumnId> {
        let mut cols: Vec<ColumnId> = def.bitmap_positions().iter().map(|p| p.column).collect();
        cols.sort_unstable();
        cols.dedup();
        cols
    }

    fn prepare_index_ops(
        def: &IndexDef,
        _spec: &Self::Spec,
        table_def: &TableDef,
        ops: &[(RowId, &WriteOp)],
        proj_cols: &[ColumnId],
        old_by_row: &BTreeMap<RowId, Vec<Value>>,
    ) -> (Vec<Self::RowChange>, Self::ChangeMeta) {
        let positions = def.bitmap_positions();
        let pos_proj_idx: Vec<Option<usize>> = positions
            .iter()
            .map(|p| proj_cols.binary_search(&p.column).ok())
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
                WriteOp::Update(..) | WriteOp::Delete(..) => old_by_row.get(&id).map(|vals| {
                    positions
                        .iter()
                        .zip(&pos_proj_idx)
                        .map(|(p, pi)| p.code_of(&vals[pi.expect("bitmap column in projection")]))
                        .collect::<Vec<Value>>()
                }),
                WriteOp::Patch(row, changed, ..) => old_by_row.get(&id).map(|vals| {
                    positions
                        .iter()
                        .zip(&pos_proj_idx)
                        .map(|(p, pi)| {
                            if changed.contains(&p.column) {
                                p.code_of(&vals[pi.expect("bitmap column in projection")])
                            } else {
                                p.code_of(row.slot(table_def, p.column))
                            }
                        })
                        .collect::<Vec<Value>>()
                }),
            };
            let new_codes = match op {
                WriteOp::Insert(row) | WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                    Some(extract_bitmap_codes(def, table_def, row))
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
        (changes, skips)
    }

    fn has_prepared_work(changes: &[Self::RowChange], skips: &Self::ChangeMeta) -> bool {
        !changes.is_empty() || skips.iter().any(|&s| s > 0)
    }

    fn build_base_segment(
        def: &IndexDef,
        spec: &Self::Spec,
        table_def: &TableDef,
        reader: &dyn TableReader,
        lsm_storage: Option<&LsmStorage>,
        executor: Option<&dyn Executor>,
        at_ts: Timestamp,
        ctx: &BuildContext<'_>,
    ) -> Result<Option<Arc<Self::Reader>>> {
        let positions = def.bitmap_positions();
        let proj_cols: Vec<ColumnId> = positions.iter().map(|p| p.column).collect();
        let proj_slots: Vec<usize> = proj_cols.iter().map(|c| c.index()).collect();
        let mut spill =
            TempSegSpill::<Self>::new(ctx.vfs, ctx.manifest, def, spec, at_ts, ctx.cache.memory());
        let mut acc = BitmapBulkBuilder::new(spec.len());
        const MIN_BITMAP_BUILD_BYTES: u64 = 64 * 1024;
        let max_spill_cap = ctx.max_delta_bytes.max(MIN_BITMAP_BUILD_BYTES);
        let (consumer, _initial_cap) =
            ctx.maintenance_budget(max_spill_cap, MIN_BITMAP_BUILD_BYTES);
        let mut mem_guard = rizzdb_core::MemoryGuard::empty(
            ctx.cache.memory(),
            rizzdb_core::MemoryClass::MaintenanceRecovery,
        );

        let spill_bulk = |builder: &mut BitmapBulkBuilder,
                          guard: &mut rizzdb_core::MemoryGuard,
                          spill: &mut TempSegSpill<'_, Self>|
         -> Result<()> {
            if builder.is_empty() {
                return Ok(());
            }
            let taken = std::mem::replace(builder, BitmapBulkBuilder::new(spec.len()));
            guard.clear();
            let fid = alloc_segment_file_id(ctx.manifest)?;
            let seg_ref = match taken
                .write_segment(ctx.vfs, fid, def.id, def.table, spec, false, at_ts, false)
            {
                Ok(r) => r,
                Err(e) => {
                    remove_seg_file(ctx.vfs, fid);
                    return Err(e);
                }
            };
            let r = match Self::open_reader_uncached(
                ctx.vfs,
                def,
                spec,
                &seg_ref,
                ctx.cache.memory(),
            ) {
                Ok(r) => Arc::new(r),
                Err(e) => {
                    remove_seg_file(ctx.vfs, fid);
                    return Err(e);
                }
            };
            spill.push(seg_ref, r)
        };

        let mut used_clean_runs = false;
        if let Some(lsm) = lsm_storage
            && let Some(runs) = lsm.clean_column_runs_at(at_ts, &proj_slots)
            && proj_slots.iter().all(|&s| u16::try_from(s).is_ok())
        {
            used_clean_runs = true;
            let mut all_groups: Vec<(Arc<rizzdb_lsm::RunHandle>, usize)> = Vec::new();
            for run in runs {
                for g_idx in 0..run.group_count() {
                    all_groups.push((Arc::clone(&run), g_idx));
                }
            }
            if all_groups.is_empty() {
                return Ok(None);
            }
            let pos_owned: Vec<BitmapColumn> = positions.to_vec();
            crate::seg_store::run_clean_run_waves(
                ctx,
                &consumer,
                executor,
                def.id,
                &all_groups,
                max_spill_cap,
                MIN_BITMAP_BUILD_BYTES,
                |slice, per_shard_budget, closing| {
                    let slots = proj_slots.clone();
                    let pos_defs = pos_owned.clone();
                    Box::new(move || {
                        let (shard, consumed) = build_bitmap_shard_from_groups(
                            &slice,
                            &slots,
                            &pos_defs,
                            per_shard_budget,
                            &*closing,
                        )?;
                        let est = shard.approx_bytes();
                        Ok((shard, consumed, est))
                    })
                },
                |shards, _is_final| {
                    let cur_cap = consumer
                        .fair_budget(MIN_BITMAP_BUILD_BYTES)
                        .min(max_spill_cap);
                    for shard in shards {
                        ctx.check_closing()?;
                        acc.merge_from(shard);
                        let est = acc.approx_bytes();
                        if est >= cur_cap || !mem_guard.try_resize(est) {
                            spill_bulk(&mut acc, &mut mem_guard, &mut spill)?;
                        }
                    }
                    Ok(())
                },
            )?;
        }

        if !used_clean_runs {
            let mut cursor = reader.scan(
                at_ts,
                crate::table::ScanRequest::columns(RowIdRange::all(), table_def, &proj_cols, &[]),
            )?;
            let mut row_ids: Vec<u64> = Vec::new();
            loop {
                ctx.check_closing()?;
                ctx.maybe_spill_concurrent_deltas()?;
                let cur_cap = consumer
                    .fair_budget(MIN_BITMAP_BUILD_BYTES)
                    .min(max_spill_cap);
                let chunk = cursor.next_chunk(ctx.work_batch)?;
                let batch = chunk.fetched.into_batch().expect("a projected scan");
                if !batch.row_ids.is_empty() {
                    row_ids.clear();
                    row_ids.extend(batch.row_ids.iter().map(|r| r.sequence));
                    acc.add_live_rows(&row_ids);
                    for (p_idx, pos_def) in positions.iter().enumerate() {
                        acc.add_column_rows(p_idx, pos_def, &batch.columns[p_idx], &row_ids);
                    }
                    let est = acc.approx_bytes();
                    if est >= cur_cap || !mem_guard.try_resize(est) {
                        spill_bulk(&mut acc, &mut mem_guard, &mut spill)?;
                    }
                }
                if !chunk.more {
                    break;
                }
            }
        }
        mem_guard.clear();

        if acc.is_empty() && spill.is_empty() {
            return Ok(None);
        }

        let base_ref = if spill.is_empty() {
            let fid = alloc_segment_file_id(ctx.manifest)?;
            match acc.write_segment(ctx.vfs, fid, def.id, def.table, spec, true, at_ts, true) {
                Ok(r) => r,
                Err(e) => {
                    remove_seg_file(ctx.vfs, fid);
                    return Err(e);
                }
            }
        } else {
            spill_bulk(&mut acc, &mut mem_guard, &mut spill)?;
            spill.finish_base()?
        };

        crate::seg_store::finish_base_segment_reader::<Self>(ctx, def, spec, base_ref)
    }

    fn extract_recovery_change(
        def: &IndexDef,
        _spec: &Self::Spec,
        row_id: RowId,
        proj_cols: &[ColumnId],
        old_vals: Option<&[Value]>,
        new_vals: Option<&[Value]>,
    ) -> Option<Self::RowChange> {
        let positions = def.bitmap_positions();
        let map_vals = |vals: &[Value]| -> Vec<Value> {
            positions
                .iter()
                .map(|p| {
                    let idx = proj_cols
                        .binary_search(&p.column)
                        .expect("bitmap column in projection");
                    p.code_of(&vals[idx])
                })
                .collect()
        };
        let old_codes = old_vals.map(map_vals);
        let new_codes = new_vals.map(map_vals);
        if old_codes == new_codes {
            return None;
        }
        Some(BitmapRowChange {
            row_seq: row_id.sequence,
            old_codes,
            new_codes,
        })
    }

    fn count_build_stat() -> bool {
        true
    }
}

/// Plain mutable base-build accumulator for `BitmapFamily` (avoids per-row `Vec<Value>`
/// allocations and persistent `PMap`/`PBitmap` CoW overhead during bulk index builds).
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct BitmapBulkBuilder {
    positions: Vec<BTreeMap<Value, Candidates>>,
    live_ins: Candidates,
    row_count: u64,
    approx_bytes: u64,
}

impl BitmapBulkBuilder {
    fn new(pos_count: usize) -> Self {
        Self {
            positions: (0..pos_count).map(|_| BTreeMap::new()).collect(),
            live_ins: Candidates::new(),
            row_count: 0,
            approx_bytes: 0,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.row_count == 0
    }

    #[inline]
    fn approx_bytes(&self) -> u64 {
        self.approx_bytes
    }

    fn add_live_rows(&mut self, row_ids: &[u64]) {
        for &rid in row_ids {
            self.live_ins.insert(rid);
        }
        self.row_count = self.row_count.saturating_add(row_ids.len() as u64);
        self.approx_bytes = self
            .approx_bytes
            .saturating_add((row_ids.len() as u64).saturating_mul(2));
    }

    fn insert_single(&mut self, p_idx: usize, key: Value, rid: u64) {
        let key_bytes = 64u64.saturating_add(key.heap_bytes() as u64);
        match self.positions[p_idx].entry(key) {
            std::collections::btree_map::Entry::Occupied(mut e) => {
                e.get_mut().insert(rid);
                self.approx_bytes = self.approx_bytes.saturating_add(2);
            }
            std::collections::btree_map::Entry::Vacant(e) => {
                let mut bm = Candidates::new();
                bm.insert(rid);
                e.insert(bm);
                self.approx_bytes = self
                    .approx_bytes
                    .saturating_add(key_bytes.saturating_add(2));
            }
        }
    }

    fn merge_entry(&mut self, p_idx: usize, key: Value, bm: Candidates) {
        if bm.is_empty() {
            return;
        }
        let added = bm.len();
        let key_bytes = 64u64.saturating_add(key.heap_bytes() as u64);
        match self.positions[p_idx].entry(key) {
            std::collections::btree_map::Entry::Occupied(mut e) => {
                e.get_mut().or_assign(&bm);
                self.approx_bytes = self.approx_bytes.saturating_add(added.saturating_mul(2));
            }
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(bm);
                self.approx_bytes = self
                    .approx_bytes
                    .saturating_add(key_bytes.saturating_add(added.saturating_mul(2)));
            }
        }
    }

    fn add_column_rows(
        &mut self,
        p_idx: usize,
        pos_def: &BitmapColumn,
        col: &Column,
        row_ids: &[u64],
    ) {
        let validity = col.validity();
        debug_assert_eq!(validity.len(), row_ids.len());
        let dt = col.data_type();
        let mut null_bm = Candidates::new();
        match (&pos_def.bands, dt, col.data()) {
            (None, rizzdb_core::DataType::Text, ColumnVec::Dict(d)) => {
                let mut per_code = vec![Candidates::new(); d.code_count()];
                for ((&code, &valid), &rid) in
                    d.codes.iter().zip(validity.iter()).zip(row_ids.iter())
                {
                    if valid {
                        per_code[code as usize].insert(rid);
                    } else {
                        null_bm.insert(rid);
                    }
                }
                for (code, bm) in per_code.into_iter().enumerate() {
                    if !bm.is_empty() {
                        let s = Arc::clone(d.string(code as u32));
                        self.merge_entry(p_idx, Value::Text(s), bm);
                    }
                }
            }
            (None, rizzdb_core::DataType::Bool, ColumnVec::Bool(v)) => {
                let mut t_bm = Candidates::new();
                let mut f_bm = Candidates::new();
                for ((&b, &valid), &rid) in v.iter().zip(validity.iter()).zip(row_ids.iter()) {
                    if valid {
                        if b {
                            t_bm.insert(rid);
                        } else {
                            f_bm.insert(rid);
                        }
                    } else {
                        null_bm.insert(rid);
                    }
                }
                self.merge_entry(p_idx, Value::Bool(false), f_bm);
                self.merge_entry(p_idx, Value::Bool(true), t_bm);
            }
            (None, rizzdb_core::DataType::Int64, ColumnVec::Int64(v)) => {
                let mut local: std::collections::HashMap<i64, Candidates> =
                    std::collections::HashMap::new();
                for ((&x, &valid), &rid) in v.iter().zip(validity.iter()).zip(row_ids.iter()) {
                    if valid {
                        local.entry(x).or_default().insert(rid);
                    } else {
                        null_bm.insert(rid);
                    }
                }
                for (x, bm) in local {
                    self.merge_entry(p_idx, Value::Int64(x), bm);
                }
            }
            (Some(bands), rizzdb_core::DataType::Int64, ColumnVec::Int64(v)) => {
                let i64_bounds: Option<Vec<i64>> = bands
                    .bounds()
                    .iter()
                    .map(|b| match b {
                        Value::Int64(x) => Some(*x),
                        _ => None,
                    })
                    .collect();
                if let Some(bounds) = i64_bounds {
                    let mut per_band = vec![Candidates::new(); bounds.len() + 1];
                    for ((&x, &valid), &rid) in v.iter().zip(validity.iter()).zip(row_ids.iter()) {
                        if valid {
                            let b = bounds.partition_point(|&bound| bound <= x);
                            per_band[b].insert(rid);
                        } else {
                            null_bm.insert(rid);
                        }
                    }
                    for (b, bm) in per_band.into_iter().enumerate() {
                        if !bm.is_empty() {
                            self.merge_entry(p_idx, Value::Int64(b as i64), bm);
                        }
                    }
                } else {
                    for (j, &rid) in row_ids.iter().enumerate() {
                        let code = pos_def.code_of(&col.get(j));
                        self.insert_single(p_idx, code, rid);
                    }
                    return;
                }
            }
            _ => {
                for (j, &rid) in row_ids.iter().enumerate() {
                    let code = pos_def.code_of(&col.get(j));
                    self.insert_single(p_idx, code, rid);
                }
                return;
            }
        }
        if !null_bm.is_empty() {
            let null_code = pos_def.code_of(&Value::Null);
            self.merge_entry(p_idx, null_code, null_bm);
        }
    }

    fn merge_from(&mut self, other: Self) {
        if other.is_empty() {
            return;
        }
        self.live_ins.or_assign(&other.live_ins);
        self.row_count = self.row_count.saturating_add(other.row_count);
        self.approx_bytes = self
            .approx_bytes
            .saturating_add(other.row_count.saturating_mul(2));
        for (p_idx, map) in other.positions.into_iter().enumerate() {
            for (k, bm) in map {
                self.merge_entry(p_idx, k, bm);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_segment(
        self,
        vfs: &dyn Vfs,
        file_id: FileId,
        index: rizzdb_core::IndexId,
        table: rizzdb_core::TableId,
        spec: &[PositionHeader],
        is_base: bool,
        at_ts: Timestamp,
        sync: bool,
    ) -> Result<IndexSegmentRef> {
        let mut writer = BitmapSegmentWriter::create(vfs, file_id, spec.to_vec())?
            .with_sync(sync)
            .with_level_trees(is_base && sync);
        for (p_idx, map) in self.positions.into_iter().enumerate() {
            writer.begin_stream(p_idx, Polarity::Add)?;
            for (val, bm) in map {
                if !bm.is_empty() {
                    writer.push_entry(val, bm)?;
                }
            }
        }
        let min_ts = if is_base { Timestamp::ZERO } else { at_ts };
        let row_count = if is_base {
            self.live_ins.len()
        } else {
            self.row_count
        };
        writer.finish(
            index,
            table,
            is_base,
            min_ts,
            at_ts,
            at_ts,
            row_count,
            self.live_ins,
            Candidates::new(),
        )
    }
}

fn build_bitmap_shard_from_groups(
    groups: &[(Arc<rizzdb_lsm::RunHandle>, usize)],
    proj_slots: &[usize],
    positions: &[BitmapColumn],
    max_build_bytes: u64,
    closing: &(dyn Fn() -> bool + Send + Sync),
) -> Result<(BitmapBulkBuilder, usize)> {
    let mut builder = BitmapBulkBuilder::new(positions.len());
    let mut doc_ids_u32: Vec<u32> = Vec::new();
    let mut row_ids: Vec<u64> = Vec::new();
    let mut consumed = 0usize;
    for (idx, (run, g_idx)) in groups.iter().enumerate() {
        if closing() {
            return Err(Error::Closed);
        }
        let dir = run.groups()?;
        let g = &dir[*g_idx];
        crate::lsm::clean_group_doc_ids(run, *g_idx, g, &mut doc_ids_u32)?;
        if !doc_ids_u32.is_empty() {
            row_ids.clear();
            row_ids.extend(doc_ids_u32.iter().map(|&d| u64::from(d)));
            builder.add_live_rows(&row_ids);
            for (p_idx, (&slot, pos_def)) in proj_slots.iter().zip(positions.iter()).enumerate() {
                let chunk =
                    run.chunk_for_scan(*g_idx, rizzdb_lsm::group::ChunkId::Slot(slot as u16))?;
                let col =
                    chunk
                        .slot()
                        .decode_all_column()
                        .map_err(|reason| Error::StorageCorrupted {
                            file: run.name().to_owned(),
                            offset: 0,
                            reason,
                        })?;
                builder.add_column_rows(p_idx, pos_def, &col, &row_ids);
            }
        }
        consumed = idx + 1;
        if builder.approx_bytes() >= max_build_bytes {
            break;
        }
    }
    Ok((builder, consumed))
}
