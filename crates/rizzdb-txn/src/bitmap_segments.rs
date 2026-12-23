//! Bitmap & facet [`SegmentFamily`] adapter over [`SegmentedIndexStore`] (`ADR-0107`, `ADR-0083`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rizzdb_core::{ColumnId, IndexDef, IndexKind, Result, Row, RowId, TableDef, Timestamp, Value};
use rizzdb_index::segment::bitmap::{BitmapSegmentExpect, BitmapSegmentReader, PositionHeader};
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
        memtable_bytes: u64,
        memory_slot: Option<rizzdb_core::MemorySlot>,
    ) -> Self {
        let max_delta_bytes =
            (memtable_bytes / 2).clamp(MIN_MAX_DELTA_BYTES, DEFAULT_MAX_DELTA_BYTES);
        SegmentedIndexStore::new(
            Arc::new(BlockCacheAdapter::new(cache, file_pool)),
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
    ) -> Result<Self::Reader> {
        let expect = BitmapSegmentExpect {
            def: def.clone(),
            positions: spec.clone(),
        };
        BitmapSegmentReader::open_uncached(vfs, seg_ref, &expect)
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
        _lsm_storage: Option<&LsmStorage>,
        _executor: Option<&dyn Executor>,
        at_ts: Timestamp,
        ctx: &BuildContext<'_>,
    ) -> Result<Option<Arc<Self::Reader>>> {
        let proj_cols: Vec<ColumnId> = def.bitmap_positions().iter().map(|p| p.column).collect();
        let mut delta = BitmapDelta::empty(spec.len());
        let mut spill = TempSegSpill::<Self>::new(ctx.vfs, ctx.manifest, def, spec, at_ts);
        let mut batch_changes: Vec<BitmapRowChange> = Vec::with_capacity(ctx.work_batch.min(4096));
        let mut any_row = false;

        let mut cursor = reader.scan(
            at_ts,
            crate::table::ScanRequest::columns(RowIdRange::all(), table_def, &proj_cols, &[]),
        )?;
        loop {
            ctx.check_closing()?;
            ctx.maybe_spill_concurrent_deltas()?;
            let chunk = cursor.next_chunk(ctx.work_batch)?;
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
                if delta.approx_bytes() >= ctx.max_delta_bytes {
                    spill.spill_delta(&mut delta)?;
                }
            }
            if !chunk.more {
                break;
            }
        }
        if !any_row {
            return Ok(None);
        }

        let base_ref = if spill.is_empty() {
            let fid = alloc_segment_file_id(ctx.manifest)?;
            match Self::flush_delta(ctx.vfs, fid, def, spec, &delta, true, at_ts, at_ts) {
                Ok(r) => r,
                Err(e) => {
                    remove_seg_file(ctx.vfs, fid);
                    return Err(e);
                }
            }
        } else {
            spill.spill_delta(&mut delta)?;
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
