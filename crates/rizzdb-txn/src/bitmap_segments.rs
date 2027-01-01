//! Bitmap & facet [`SegmentFamily`] adapter over [`SegmentedIndexStore`] (`docs/internals/indexes-and-segments.md`, `ADR-0083`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rizzdb_core::{
    BitmapColumn, Column, ColumnId, ColumnVec, IndexDef, IndexKind, Result, Row, RowId, TableDef,
    Timestamp, Value,
};
use rizzdb_index::pbitmap::Candidates;
use rizzdb_index::segment::bitmap::{
    BitmapSegmentExpect, BitmapSegmentReader, BitmapSegmentWriter, Polarity, PositionHeader,
};
use rizzdb_index::segment::delta::{BitmapDelta, BitmapRowChange};
use rizzdb_index::segment::eval::BitmapSnapshot;
use rizzdb_index::segment::merge::{flush_delta_to_segment, merge_bitmap_segments};
use rizzdb_log::Vfs;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};

use crate::seg_store::{
    BuildContext, CapturedSegmentIndex, LiveSegmentIndex, PreparedSegCommit, RecoveredSegLive,
    SegmentFamily, SegmentedIndexStore, StagedSegmentCheckpoint, TempSegSpill,
    collect_clean_run_groups, decode_run_chunk, finish_base_segment_reader, for_each_clean_group,
    run_clean_run_waves, scan_table_columns_bounded, write_single_base_segment,
};
use crate::table::TableReader;

pub(crate) use crate::seg_store::{
    BlockCacheAdapter, DEFAULT_MAX_DELTA_BYTES, MIN_MAX_DELTA_BYTES,
};

/// Per-position atomic metrics for a live segmented bitmap index.
#[derive(Default)]
pub(crate) struct BitmapMetrics {
    /// Per-position count of row mutations applied to this index's dirty sets.
    pub(crate) dirty_inserts: Vec<AtomicU64>,
    /// Per-position count of full-row updates skipped because the indexed value did not change.
    pub(crate) unchanged_skips: Vec<AtomicU64>,
}

/// [`SegmentFamily`] implementation for `IndexKind::Bitmap` (`docs/internals/indexes-and-segments.md`).
#[derive(Debug)]
pub(crate) struct BitmapFamily;

pub(crate) type BitmapSegmentStore = SegmentedIndexStore<BitmapFamily>;
pub(crate) type LiveBitmapIndex = LiveSegmentIndex<BitmapFamily>;
pub(crate) type PreparedBitmapCommit = PreparedSegCommit<BitmapFamily>;
pub(crate) type CapturedBitmapIndex = CapturedSegmentIndex<BitmapFamily>;
pub(crate) type StagedBitmapCheckpoint = StagedSegmentCheckpoint<BitmapFamily>;
pub(crate) type RecoveredBitmapLive = RecoveredSegLive<BitmapFamily>;

/// Creates an empty bitmap store backed by `BlockCache` + shared `FilePool` (`ADR-0106`).
pub(crate) fn new_bitmap_store(
    cache: Arc<rizzdb_lsm::BlockCache>,
    file_pool: Arc<rizzdb_log::FilePool>,
    memory: Arc<rizzdb_core::MemoryManager>,
    memtable_bytes: u64,
    memory_slot: rizzdb_core::MemorySlot,
) -> BitmapSegmentStore {
    let max_delta_bytes = (memtable_bytes / 2).clamp(MIN_MAX_DELTA_BYTES, DEFAULT_MAX_DELTA_BYTES);
    SegmentedIndexStore::new(
        Arc::new(BlockCacheAdapter::new(cache, file_pool, memory)),
        max_delta_bytes,
        memory_slot,
    )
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

    fn merge_change_meta(dst: &mut Self::ChangeMeta, more: Self::ChangeMeta) {
        if dst.len() < more.len() {
            dst.resize(more.len(), 0);
        }
        for (d, m) in dst.iter_mut().zip(more) {
            *d = d.saturating_add(m);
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

    fn make_snapshot(p: crate::seg_store::SnapshotParts<'_, Self>) -> Self::Snapshot {
        BitmapSnapshot {
            index: p.def.id,
            table: p.def.table,
            positions: p.spec.clone(),
            base: p.base,
            deltas: p.deltas,
            frozen: p.frozen,
            active: p.active,
            lower: p.lower,
            upper: p.upper,
        }
    }

    fn open_reader(p: crate::seg_store::OpenSegParams<'_, Self>) -> Result<Self::Reader> {
        let expect = BitmapSegmentExpect {
            def: p.def.clone(),
            positions: p.spec.clone(),
        };
        BitmapSegmentReader::open(p.vfs, p.seg_ref, &expect, p.cache)
    }

    fn flush_delta(p: crate::seg_store::FlushSegParams<'_, Self>) -> Result<IndexSegmentRef> {
        flush_delta_to_segment(
            p.vfs,
            p.file_id,
            p.def.id,
            p.def.table,
            p.spec.clone(),
            p.delta,
            p.as_base,
            p.prev_lower,
            p.version_horizon,
        )
    }

    fn merge_segments(
        p: crate::seg_store::MergeSegParams<'_, Self>,
    ) -> Result<(IndexSegmentRef, Timestamp)> {
        merge_bitmap_segments(
            p.vfs,
            p.file_id,
            p.def.id,
            p.def.table,
            p.spec.clone(),
            p.base,
            p.deltas,
            p.as_base,
            p.version_horizon,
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
        def.bitmap_positions().iter().map(|p| p.column).collect()
    }

    fn prepare_index_ops(
        def: &IndexDef,
        _spec: &Self::Spec,
        table_def: &TableDef,
        ops: &[(RowId, crate::seg_store::SegWriteOp<'_>)],
        proj_cols: &[ColumnId],
        old_by_row: &BTreeMap<RowId, Vec<Value>>,
    ) -> (Vec<Self::RowChange>, Self::ChangeMeta) {
        use crate::seg_store::SegWriteOp;
        let positions = def.bitmap_positions();
        let pos_proj_idx: Vec<Option<usize>> = positions
            .iter()
            .map(|p| proj_cols.binary_search(&p.column).ok())
            .collect();
        let mut changes = Vec::with_capacity(ops.len());
        let mut skips = vec![0u64; positions.len()];
        for &(id, op) in ops {
            if let SegWriteOp::Patch(_, changed) = op
                && !positions.iter().any(|p| changed.contains(&p.column))
            {
                continue;
            }
            let old_codes = match op {
                SegWriteOp::Insert(_) | SegWriteOp::Cancelled => None,
                SegWriteOp::Update(_) | SegWriteOp::Delete => old_by_row.get(&id).map(|vals| {
                    positions
                        .iter()
                        .zip(&pos_proj_idx)
                        .map(|(p, pi)| p.code_of(&vals[pi.expect("bitmap column in projection")]))
                        .collect::<Vec<Value>>()
                }),
                SegWriteOp::Patch(row, changed) => old_by_row.get(&id).map(|vals| {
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
                SegWriteOp::Insert(row) | SegWriteOp::Update(row) | SegWriteOp::Patch(row, _) => {
                    Some(extract_bitmap_codes(def, table_def, row))
                }
                SegWriteOp::Delete | SegWriteOp::Cancelled => None,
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
        lsm_storage: Option<&rizzdb_store::LsmAuthority>,
        executor: Option<&dyn crate::seg_store::BuildExecutor>,
        at_ts: Timestamp,
        ctx: &BuildContext<'_>,
    ) -> Result<Option<Arc<Self::Reader>>> {
        let positions = def.bitmap_positions();
        let proj_cols: Vec<ColumnId> = positions.iter().map(|p| p.column).collect();
        let proj_slots: Vec<usize> = proj_cols.iter().map(|c| c.index()).collect();
        let mut spill =
            TempSegSpill::<Self>::new(ctx.vfs, ctx.manifest, def, spec, at_ts, ctx.cache);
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
            spill.push_written(|vfs, fid| {
                taken.write_segment(vfs, fid, def.id, def.table, spec, false, at_ts, false)
            })
        };

        let mut used_clean_runs = false;
        if let Some(all_groups) = collect_clean_run_groups(lsm_storage, at_ts, &proj_slots) {
            used_clean_runs = true;
            if all_groups.is_empty() {
                return Ok(None);
            }
            let pos_owned: Vec<BitmapColumn> = positions.to_vec();
            run_clean_run_waves(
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
        mem_guard.clear();

        if !used_clean_runs {
            let mut row_ids: Vec<u64> = Vec::new();
            scan_table_columns_bounded(
                ctx,
                &consumer,
                reader,
                table_def,
                &proj_cols,
                at_ts,
                ctx.work_batch,
                MIN_BITMAP_BUILD_BYTES,
                max_spill_cap,
                |batch, cur_cap, guard| {
                    if !batch.row_ids.is_empty() {
                        row_ids.clear();
                        row_ids.extend(batch.row_ids.iter().map(|r| r.sequence));
                        acc.add_live_rows(&row_ids);
                        for (p_idx, pos_def) in positions.iter().enumerate() {
                            acc.add_column_rows(p_idx, pos_def, &batch.columns[p_idx], &row_ids);
                        }
                        let est = acc.approx_bytes();
                        if est >= cur_cap || !guard.try_resize(est) {
                            spill_bulk(&mut acc, guard, &mut spill)?;
                        }
                    }
                    Ok(())
                },
            )?;
        }

        if acc.is_empty() && spill.is_empty() {
            return Ok(None);
        }

        let base_ref = if spill.is_empty() {
            write_single_base_segment(ctx, |vfs, fid| {
                acc.write_segment(vfs, fid, def.id, def.table, spec, true, at_ts, true)
            })?
        } else {
            spill_bulk(&mut acc, &mut mem_guard, &mut spill)?;
            spill.finish_base()?
        };

        finish_base_segment_reader::<Self>(ctx, def, spec, base_ref)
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
                // alloc-bounded: resident dictionary code count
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
                let mut local: rizzdb_core::FxMap<i64, Candidates> = rizzdb_core::FxMap::new();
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
    let mut row_ids: Vec<u64> = Vec::new();
    let consumed = for_each_clean_group(groups, closing, |run, g_idx, doc_ids_u32| {
        if !doc_ids_u32.is_empty() {
            row_ids.clear();
            row_ids.extend(doc_ids_u32.iter().map(|&d| u64::from(d)));
            builder.add_live_rows(&row_ids);
            for (p_idx, (&slot, pos_def)) in proj_slots.iter().zip(positions.iter()).enumerate() {
                let chunk =
                    run.chunk_for_scan(g_idx, rizzdb_lsm::group::ChunkId::Slot(slot as u16))?;
                let col = decode_run_chunk(run, chunk.slot())?;
                builder.add_column_rows(p_idx, pos_def, &col, &row_ids);
            }
        }
        Ok(builder.approx_bytes() >= max_build_bytes)
    })?;
    Ok((builder, consumed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::{
        BitmapColumn, ColumnId, DataType, IndexDef, IndexId, IndexKind, MemoryManager, TableId,
    };
    use rizzdb_index::segment::SegmentDelta;
    use rizzdb_index::segment::cache::SegmentCache;
    use rizzdb_log::{FilePool, SimVfs};

    fn test_bitmap_def_and_spec() -> (IndexDef, Vec<PositionHeader>) {
        let col = BitmapColumn {
            column: ColumnId::new(0),
            bands: None,
        };
        let def = IndexDef {
            id: IndexId::new(10),
            table: TableId::new(1),
            name: "bm_idx".to_owned(),
            kind: IndexKind::Bitmap { columns: vec![col] },
        };
        let spec = vec![PositionHeader {
            column: ColumnId::new(0),
            data_type: DataType::Int64,
            bands: None,
        }];
        (def, spec)
    }

    #[test]
    fn temp_seg_spill_tiered_compaction_logarithmic_write_amp_and_drop_cleanup() {
        let run_spills = |spill_count: usize| -> (u64, u64, usize) {
            let vfs = Arc::new(SimVfs::new(0xBEEF_0000 + spill_count as u64));
            let cp = rizzdb_log::checkpoint::bootstrap(vfs.clone()).unwrap();
            let manifest = crate::authority::ManifestMutex::new(cp);
            let pool = Arc::new(FilePool::new(vfs.clone(), 8));
            let mem = MemoryManager::new(32 << 20);
            let cache: Arc<dyn SegmentCache> = rizzdb_seg::uncached_segment_cache(mem, Some(pool));
            let (def, spec) = test_bitmap_def_and_spec();
            let at_ts = Timestamp::new(1);
            let mut spill = TempSegSpill::<BitmapFamily>::new(
                vfs.as_ref(),
                &manifest,
                &def,
                &spec,
                at_ts,
                &cache,
            );

            let rows_per_spill = 128u64;
            for s in 0..spill_count {
                let mut delta = BitmapDelta::empty(spec.len());
                let mut changes = Vec::with_capacity(rows_per_spill as usize);
                for r in 0..rows_per_spill {
                    let seq = (s as u64) * rows_per_spill + r + 1;
                    changes.push(BitmapRowChange {
                        row_seq: seq,
                        old_codes: None,
                        new_codes: Some(vec![Value::Int64((seq % 64) as i64)]),
                    });
                }
                delta.apply_row_changes(at_ts, &changes);
                spill.spill_delta(&mut delta).unwrap();
            }
            let base_ref = spill.finish_base().unwrap();
            let total_seg_bytes = vfs.appended_bytes_ending(".seg");
            // Only the single final base `.seg` file may remain on disk.
            let remaining_segs: Vec<String> = vfs
                .list()
                .unwrap()
                .into_iter()
                .filter(|n| n.ends_with(".seg"))
                .collect();
            (total_seg_bytes, base_ref.row_count, remaining_segs.len())
        };

        let (bytes_n, rows_n, rem_n) = run_spills(16);
        let (bytes_4n, rows_4n, rem_4n) = run_spills(64);
        assert_eq!(rows_n, 16 * 128);
        assert_eq!(rows_4n, 64 * 128);
        assert_eq!(rem_n, 1);
        assert_eq!(rem_4n, 1);
        // Flat O(N^2) compaction into slot 0 would scale 4N -> ~16x bytes written; tiered
        // O(N log_8 N) scales by ~4x-6x (strictly well below 8x).
        assert!(
            bytes_4n <= bytes_n * 8,
            "expected logarithmic TempSegSpill write amp for 4N vs N: N={bytes_n}, 4N={bytes_4n} (ratio={:.2}x)",
            bytes_4n as f64 / bytes_n.max(1) as f64
        );

        // Dropping an unfinished TempSegSpill deletes all intermediate `.seg` files.
        let vfs = Arc::new(SimVfs::new(0xDEAD_BEEF));
        let cp = rizzdb_log::checkpoint::bootstrap(vfs.clone()).unwrap();
        let manifest = crate::authority::ManifestMutex::new(cp);
        let mem = MemoryManager::new(16 << 20);
        let cache: Arc<dyn SegmentCache> = rizzdb_seg::uncached_segment_cache(mem, None);
        let (def, spec) = test_bitmap_def_and_spec();
        {
            let mut spill = TempSegSpill::<BitmapFamily>::new(
                vfs.as_ref(),
                &manifest,
                &def,
                &spec,
                Timestamp::new(1),
                &cache,
            );
            for s in 0..10u64 {
                let mut delta = BitmapDelta::empty(spec.len());
                delta.apply_row_changes(
                    Timestamp::new(1),
                    &[BitmapRowChange {
                        row_seq: s + 1,
                        old_codes: None,
                        new_codes: Some(vec![Value::Int64(s as i64)]),
                    }],
                );
                spill.spill_delta(&mut delta).unwrap();
            }
            assert!(vfs.list().unwrap().iter().any(|n| n.ends_with(".seg")));
        }
        assert!(
            !vfs.list().unwrap().iter().any(|n| n.ends_with(".seg")),
            "Drop on TempSegSpill must delete all un-finished temp `.seg` files"
        );
    }

    #[test]
    fn recovered_seg_map_drop_cleans_up_spilled_files() {
        let vfs = Arc::new(SimVfs::new(0x5E60_CAFE));
        let cp = rizzdb_log::checkpoint::bootstrap(vfs.clone()).unwrap();
        let manifest = crate::authority::ManifestMutex::new(cp);
        let pool = Arc::new(FilePool::new(vfs.clone(), 4));
        let mem = MemoryManager::new(16 << 20);
        let cache: Arc<dyn SegmentCache> =
            rizzdb_seg::uncached_segment_cache(mem, Some(Arc::clone(&pool)));
        let (def, spec) = test_bitmap_def_and_spec();

        let fid = rizzdb_seg::alloc_segment_file_id(&manifest).unwrap();
        let mut delta = BitmapDelta::empty(spec.len());
        delta.apply_row_changes(
            Timestamp::new(2),
            &[BitmapRowChange {
                row_seq: 1,
                old_codes: None,
                new_codes: Some(vec![Value::Int64(7)]),
            }],
        );
        let seg_ref = BitmapFamily::flush_delta(rizzdb_seg::FlushSegParams {
            vfs: vfs.as_ref(),
            file_id: fid,
            def: &def,
            spec: &spec,
            delta: &delta,
            as_base: false,
            prev_lower: Timestamp::new(1),
            version_horizon: Timestamp::new(1),
        })
        .unwrap();
        let reader = Arc::new(
            BitmapFamily::open_reader(rizzdb_seg::OpenSegParams {
                vfs: vfs.as_ref(),
                def: &def,
                spec: &spec,
                seg_ref: &seg_ref,
                cache,
            })
            .unwrap(),
        );
        assert!(vfs.list().unwrap().iter().any(|n| n.ends_with(".seg")));

        {
            let mut map = rizzdb_seg::RecoveredSegMap::<BitmapFamily>::new(
                vfs.clone(),
                Some(Arc::clone(&pool)),
            );
            map.active.insert(
                def.id,
                rizzdb_seg::RecoveredSeg {
                    def,
                    spec: spec.clone(),
                    base: None,
                    deltas: Vec::new(),
                    active: BitmapDelta::empty(spec.len()),
                    spilled: vec![(seg_ref, reader)],
                    replay_from: Timestamp::new(1),
                    lower: Timestamp::new(1),
                    upper: Timestamp::new(2),
                    bytes_read: 0,
                    force_pending_retry: false,
                },
            );
        }
        assert!(
            !vfs.list().unwrap().iter().any(|n| n.ends_with(".seg")),
            "Drop on RecoveredSegMap must remove un-installed seg.spilled files"
        );
    }
}
