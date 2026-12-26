//! Dynamic JSON path bitmap `SegmentFamily` adapter and MVCC query evaluator
//! (`ADR-0107`, `ADR-0083`, `ADR-0049`).

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::Arc;

use rizzdb_core::{
    ColumnId, DataType, Error, IndexDef, IndexId, IndexKind, Result, RowId, TableDef, TableId,
    Timestamp, Value, ValueRange, coerce_shredded_scalar, json_extract_scalar, json_extract_typed,
};
use rizzdb_index::pbitmap::{Candidates, DenseCandidates};
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::json_bitmap::{
    JsonBitmapDelta, JsonBitmapSegmentReader, JsonBitmapSnapshot, JsonBitmapStats, JsonRowChange,
    JsonSegmentExpect, PreparedJsonKeySet, flush_json_delta_to_segment, merge_json_bitmap_segments,
};
use rizzdb_log::Vfs;
use rizzdb_log::checkpoint::RetireQueue;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};

use crate::seg_store::{
    BuildContext, CapturedSegmentIndex, DEFAULT_MAX_DELTA_BYTES, LiveSegmentIndex,
    PreparedSegCommit, RecoveredSegLive, SegmentFamily, SegmentedIndexStore,
    StagedSegmentCheckpoint, TempSegSpill, alloc_segment_file_id, remove_seg_file,
};
use crate::table::{LsmStorage, Projection, RowIdRange, TableReader};
use crate::txn::WriteOp;
use crate::{Engine, EngineInner, Executor};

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
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub struct JsonFacetResult {
    /// Rows matching all base, range, and selection conditions.
    pub matched: usize,
    /// Per counted JSON path: `(value, count)` pairs in sorted `Value` order, excluding zeros.
    pub columns: Vec<Vec<(Value, usize)>>,
    /// Number of committed rows fetched from storage for MVCC/overflow rechecks.
    pub rows_fetched: usize,
}

/// [`SegmentFamily`] implementation for `IndexKind::JsonBitmap` (`ADR-0107`).
#[derive(Debug)]
pub(crate) struct JsonBitmapFamily;

pub(crate) type JsonBitmapStore = SegmentedIndexStore<JsonBitmapFamily>;
pub(crate) type LiveJsonBitmap = LiveSegmentIndex<JsonBitmapFamily>;
pub(crate) type PreparedJsonCommit = PreparedSegCommit<JsonBitmapFamily>;
pub(crate) type CapturedJsonBitmapIndex = CapturedSegmentIndex<JsonBitmapFamily>;
pub(crate) type StagedJsonBitmapCheckpoint = StagedSegmentCheckpoint<JsonBitmapFamily>;
pub(crate) type RecoveredJsonBitmapLive = RecoveredSegLive<JsonBitmapFamily>;

impl SegmentFamily for JsonBitmapFamily {
    const FAMILY: IndexSegmentFamily = IndexSegmentFamily::JsonBitmap;
    const INSTALL_ERR_PROBE: &'static str = "json_bitmap.install_edit_retire_queue";

    type Spec = ColumnId;
    type Delta = JsonBitmapDelta;
    type Reader = JsonBitmapSegmentReader;
    type Snapshot = JsonBitmapSnapshot;
    type RowChange = JsonRowChange;
    type ChangeMeta = ();
    type PrebuiltMeta = ();
    type Metrics = ();

    fn empty_delta(_spec: &Self::Spec) -> Self::Delta {
        JsonBitmapDelta::empty()
    }

    fn delta_is_empty(delta: &Self::Delta) -> bool {
        delta.is_empty()
    }

    fn delta_approx_bytes(delta: &Self::Delta) -> u64 {
        delta.approx_bytes()
    }

    fn delta_min_ts(delta: &Self::Delta) -> Option<Timestamp> {
        (!delta.is_empty()).then_some(delta.min_ts)
    }

    fn delta_max_ts(delta: &Self::Delta) -> Timestamp {
        delta.max_ts
    }

    fn delta_can_flush_as_base(delta: &Self::Delta) -> bool {
        delta.live_del.is_empty() && delta.overflow_any_del.is_empty() && delta.del.is_empty()
    }

    fn delta_apply_batch(
        delta: &mut Self::Delta,
        commit_ts: Timestamp,
        changes: &[Self::RowChange],
    ) {
        for ch in changes {
            delta.apply_row_change(commit_ts, ch);
        }
    }

    fn delta_prune_horizon(delta: &mut Self::Delta, horizon: Timestamp) -> bool {
        let before = delta.dirty_by_ts.len();
        delta.prune_dirty_up_to(horizon);
        delta.dirty_by_ts.len() != before
    }

    fn new_metrics(_spec: &Self::Spec) -> Self::Metrics {}

    fn record_batch_metrics(
        _metrics: &Self::Metrics,
        _spec: &Self::Spec,
        _changes: &[Self::RowChange],
        _meta: &Self::ChangeMeta,
    ) {
    }

    fn record_prebuilt_metrics(_metrics: &Self::Metrics, _meta: &Self::PrebuiltMeta) {}

    fn make_snapshot(
        def: &IndexDef,
        &column: &Self::Spec,
        base: Option<Arc<Self::Reader>>,
        deltas: Vec<Arc<Self::Reader>>,
        frozen: Vec<Arc<Self::Delta>>,
        active: Self::Delta,
        lower: Timestamp,
        upper: Timestamp,
    ) -> Self::Snapshot {
        JsonBitmapSnapshot {
            index: def.id,
            table: def.table,
            column,
            base,
            deltas,
            frozen,
            active,
            lower,
            upper,
        }
    }

    fn reader_file_id(reader: &Self::Reader) -> FileId {
        reader.segment_ref().file.id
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
        &column: &Self::Spec,
        seg_ref: &IndexSegmentRef,
        cache: Arc<dyn SegmentCache>,
    ) -> Result<Self::Reader> {
        let expect = JsonSegmentExpect {
            index: def.id,
            table: def.table,
            column,
            is_base: seg_ref.is_base,
        };
        JsonBitmapSegmentReader::open(vfs, seg_ref, &expect, cache)
    }

    fn open_reader_uncached(
        vfs: &dyn Vfs,
        def: &IndexDef,
        &column: &Self::Spec,
        seg_ref: &IndexSegmentRef,
        memory: Arc<rizzdb_core::MemoryManager>,
    ) -> Result<Self::Reader> {
        let expect = JsonSegmentExpect {
            index: def.id,
            table: def.table,
            column,
            is_base: seg_ref.is_base,
        };
        JsonBitmapSegmentReader::open_uncached(vfs, seg_ref, &expect, memory)
    }

    fn flush_delta(
        vfs: &dyn Vfs,
        file_id: FileId,
        def: &IndexDef,
        &column: &Self::Spec,
        delta: &Self::Delta,
        as_base: bool,
        prev_lower: Timestamp,
        version_horizon: Timestamp,
    ) -> Result<IndexSegmentRef> {
        flush_json_delta_to_segment(
            vfs,
            file_id,
            def.id,
            def.table,
            column,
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
        &column: &Self::Spec,
        base: Option<&Self::Reader>,
        deltas: &[Arc<Self::Reader>],
        as_base: bool,
        version_horizon: Timestamp,
    ) -> Result<(IndexSegmentRef, Timestamp)> {
        let seg_ref = merge_json_bitmap_segments(
            vfs,
            file_id,
            def.id,
            def.table,
            column,
            base,
            deltas,
            as_base,
            version_horizon,
        )?;
        Ok((seg_ref, version_horizon))
    }

    fn spec_from_def(def: &IndexDef, _table_def: &TableDef) -> Option<Self::Spec> {
        match def.kind {
            IndexKind::JsonBitmap { column } => Some(column),
            _ => None,
        }
    }

    fn indexed_columns(_def: &IndexDef, &column: &Self::Spec) -> Vec<ColumnId> {
        vec![column]
    }

    fn prepare_index_ops(
        _def: &IndexDef,
        &col: &Self::Spec,
        table_def: &TableDef,
        ops: &[(RowId, &WriteOp)],
        proj_cols: &[ColumnId],
        old_by_row: &BTreeMap<RowId, Vec<Value>>,
    ) -> (Vec<Self::RowChange>, Self::ChangeMeta) {
        let col_idx = proj_cols.binary_search(&col).ok();
        let mut changes = Vec::with_capacity(ops.len());
        for &(rid, op) in ops {
            match op {
                WriteOp::Insert(row) => {
                    let new_ks = PreparedJsonKeySet::from_value(row.slot(table_def, col));
                    changes.push(JsonRowChange {
                        row_id: rid.sequence,
                        old: None,
                        new: Some(new_ks),
                    });
                }
                WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                    if let WriteOp::Patch(_, patch_cols, ..) = op
                        && !patch_cols.contains(&col)
                    {
                        continue;
                    }
                    let idx = col_idx.expect("json bitmap column in projection");
                    let old_val = old_by_row
                        .get(&rid)
                        .map(|vals| &vals[idx])
                        .unwrap_or(&Value::Null);
                    let new_val = row.slot(table_def, col);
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
                    changes.push(JsonRowChange {
                        row_id: rid.sequence,
                        old: Some(PreparedJsonKeySet::default()),
                        new: None,
                    });
                }
                WriteOp::Cancelled => {}
            }
        }
        (changes, ())
    }

    fn build_base_segment(
        def: &IndexDef,
        &column: &Self::Spec,
        table_def: &TableDef,
        reader: &dyn TableReader,
        lsm_storage: Option<&LsmStorage>,
        executor: Option<&dyn Executor>,
        at_ts: Timestamp,
        ctx: &BuildContext<'_>,
    ) -> Result<Option<Arc<Self::Reader>>> {
        const MIN_JSON_BUILD_BYTES: u64 = 64 * 1024;
        let max_spill_cap = ctx.max_delta_bytes.max(MIN_JSON_DELTA_BYTES);
        let (consumer, _initial_cap) = ctx.maintenance_budget(max_spill_cap, MIN_JSON_BUILD_BYTES);
        let mut delta = JsonBitmapDelta::empty();
        let mut spill = TempSegSpill::<Self>::new(
            ctx.vfs,
            ctx.manifest,
            def,
            &column,
            at_ts,
            ctx.cache.memory(),
        );

        let used_shredded = build_json_from_shredded_runs(
            def.id,
            column,
            lsm_storage,
            executor,
            at_ts,
            max_spill_cap,
            ctx,
            &consumer,
            &mut delta,
            &mut spill,
        )?;
        if !used_shredded {
            build_json_from_scan(
                column,
                table_def,
                reader,
                at_ts,
                max_spill_cap,
                ctx,
                &consumer,
                &mut delta,
                &mut spill,
            )?;
        }

        if delta.is_empty() && spill.is_empty() {
            return Ok(None);
        }

        let base_ref = if spill.is_empty() {
            delta.min_ts = at_ts;
            delta.max_ts = at_ts;
            let fid = alloc_segment_file_id(ctx.manifest)?;
            match Self::flush_delta(ctx.vfs, fid, def, &column, &delta, true, at_ts, at_ts) {
                Ok(r) => r,
                Err(e) => {
                    remove_seg_file(ctx.vfs, fid);
                    return Err(e);
                }
            }
        } else {
            if !delta.is_empty() {
                delta.min_ts = at_ts;
                delta.max_ts = at_ts;
                spill.spill_delta(&mut delta)?;
            }
            spill.finish_base()?
        };

        crate::seg_store::finish_base_segment_reader::<Self>(ctx, def, &column, base_ref)
    }

    fn extract_recovery_change(
        _def: &IndexDef,
        &column: &Self::Spec,
        row_id: RowId,
        proj_cols: &[ColumnId],
        old_vals: Option<&[Value]>,
        new_vals: Option<&[Value]>,
    ) -> Option<Self::RowChange> {
        let idx = proj_cols
            .binary_search(&column)
            .expect("json bitmap column in projection");
        match (old_vals, new_vals) {
            (None, Some(nv)) => Some(JsonRowChange {
                row_id: row_id.sequence,
                old: None,
                new: Some(PreparedJsonKeySet::from_value(&nv[idx])),
            }),
            (Some(ov), Some(nv)) => {
                if ov[idx] == nv[idx] {
                    None
                } else {
                    Some(JsonRowChange {
                        row_id: row_id.sequence,
                        old: Some(PreparedJsonKeySet::from_value(&ov[idx])),
                        new: Some(PreparedJsonKeySet::from_value(&nv[idx])),
                    })
                }
            }
            (Some(_), None) => Some(JsonRowChange {
                row_id: row_id.sequence,
                old: Some(PreparedJsonKeySet::default()),
                new: None,
            }),
            (None, None) => None,
        }
    }

    fn min_delta_bytes() -> u64 {
        MIN_JSON_DELTA_BYTES
    }
}

#[allow(clippy::too_many_arguments)]
fn build_json_from_shredded_runs(
    index_id: IndexId,
    column: ColumnId,
    lsm_storage: Option<&LsmStorage>,
    executor: Option<&dyn Executor>,
    at_ts: Timestamp,
    spill_cap: u64,
    ctx: &BuildContext<'_>,
    consumer: &rizzdb_core::ConsumerGuard,
    delta: &mut JsonBitmapDelta,
    spill: &mut TempSegSpill<'_, JsonBitmapFamily>,
) -> Result<bool> {
    let slot = column.index();
    let (Some(lsm), Ok(slot_u16)) = (lsm_storage, u16::try_from(slot)) else {
        return Ok(false);
    };
    let Some(runs) = lsm.clean_column_runs_at(at_ts, &[slot]) else {
        return Ok(false);
    };
    let mut all_groups: Vec<(Arc<rizzdb_lsm::RunHandle>, usize)> = Vec::new();
    for run in &runs {
        for g_idx in 0..run.group_count() {
            all_groups.push((Arc::clone(run), g_idx));
        }
    }
    if all_groups.is_empty() {
        return Ok(true);
    }

    const MIN_JSON_WAVE_BYTES: u64 = 64 * 1024;
    let workers = executor.map_or(0, Executor::concurrent_workers);
    let max_workers = if workers >= 1 {
        (1 + workers).min(8)
    } else {
        1
    };
    let mut mem_guard = rizzdb_core::MemoryGuard::empty(
        ctx.cache.memory(),
        rizzdb_core::MemoryClass::MaintenanceRecovery,
    );
    let mut cursor_idx = 0usize;

    while cursor_idx < all_groups.len() {
        ctx.check_closing()?;
        ctx.maybe_spill_concurrent_deltas()?;
        let (wave_budget, _wave_guard) =
            ctx.reserve_build_wave(consumer, spill_cap, MIN_JSON_WAVE_BYTES);
        let budget_workers = (wave_budget / (MIN_JSON_WAVE_BYTES as usize)).clamp(1, max_workers);
        let groups_per_wave = if wave_budget <= 256 * 1024 {
            (budget_workers * 2).max(1)
        } else {
            (budget_workers * 8).max(8)
        };
        let end_idx = (cursor_idx + groups_per_wave).min(all_groups.len());
        let wave = &all_groups[cursor_idx..end_idx];
        cursor_idx = end_idx;

        let cur_cap = consumer.fair_budget(MIN_JSON_WAVE_BYTES).min(spill_cap);
        let num_shards = budget_workers.min(wave.len()).max(1);
        if num_shards == 1 {
            drop(_wave_guard);
            build_json_groups_into_delta(wave, slot_u16, delta)?;
            let est = delta.approx_bytes();
            if est >= cur_cap || !mem_guard.try_resize(est) {
                delta.min_ts = at_ts;
                delta.max_ts = at_ts;
                mem_guard.clear();
                spill.spill_delta(delta)?;
            }
            continue;
        }
        let mut tasks = Vec::with_capacity(num_shards);
        for s in 0..num_shards {
            let start = (s * wave.len()) / num_shards;
            let end = ((s + 1) * wave.len()) / num_shards;
            let slice = wave[start..end].to_vec();
            tasks.push(move || {
                let mut local = JsonBitmapDelta::empty();
                build_json_groups_into_delta(&slice, slot_u16, &mut local)?;
                Ok(local)
            });
        }
        let shards =
            crate::executor::run_parallel(executor, crate::TaskName::Build(index_id), tasks)?;
        drop(_wave_guard);
        for shard in shards {
            delta.merge_from_bulk(shard);
            let est = delta.approx_bytes();
            if est >= cur_cap || !mem_guard.try_resize(est) {
                delta.min_ts = at_ts;
                delta.max_ts = at_ts;
                mem_guard.clear();
                spill.spill_delta(delta)?;
            }
        }
    }
    mem_guard.clear();
    Ok(true)
}

fn build_json_groups_into_delta(
    groups: &[(Arc<rizzdb_lsm::RunHandle>, usize)],
    slot_u16: u16,
    delta: &mut JsonBitmapDelta,
) -> Result<()> {
    let mut doc_ids_u32: Vec<u32> = Vec::new();
    let mut row_ids: Vec<u64> = Vec::new();
    let mut non_null_ids: Vec<u64> = Vec::new();

    for (run, g_idx) in groups {
        let dir = run.groups()?;
        let g = &dir[*g_idx];
        crate::lsm::clean_group_doc_ids(run, *g_idx, g, &mut doc_ids_u32)?;
        if doc_ids_u32.is_empty() {
            continue;
        }
        row_ids.clear();
        row_ids.extend(doc_ids_u32.iter().map(|&d| u64::from(d)));
        delta.add_live_rows_bulk(&row_ids);
        let chunk = run.chunk_for_scan(*g_idx, rizzdb_lsm::group::ChunkId::Slot(slot_u16))?;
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
                let col =
                    sc.chunk
                        .decode_all_column()
                        .map_err(|reason| Error::StorageCorrupted {
                            file: run.name().to_owned(),
                            offset: 0,
                            reason,
                        })?;
                delta.insert_shredded_column(sc.path, &col, nn_ids);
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
            let col = vc
                .decode_all_column()
                .map_err(|reason| Error::StorageCorrupted {
                    file: run.name().to_owned(),
                    offset: 0,
                    reason,
                })?;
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
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn build_json_from_scan(
    column: ColumnId,
    table_def: &TableDef,
    reader: &dyn TableReader,
    at_ts: Timestamp,
    spill_cap: u64,
    ctx: &BuildContext<'_>,
    consumer: &rizzdb_core::ConsumerGuard,
    delta: &mut JsonBitmapDelta,
    spill: &mut TempSegSpill<'_, JsonBitmapFamily>,
) -> Result<()> {
    const MIN_JSON_SCAN_BYTES: u64 = 64 * 1024;
    let mut mem_guard = rizzdb_core::MemoryGuard::empty(
        ctx.cache.memory(),
        rizzdb_core::MemoryClass::MaintenanceRecovery,
    );
    let cols = [column];
    let mut cursor = reader.scan(
        at_ts,
        crate::table::ScanRequest::columns(RowIdRange::all(), table_def, &cols, &[]),
    )?;
    let batch_rows = ctx.work_batch.clamp(1, 4_096);
    loop {
        ctx.check_closing()?;
        ctx.maybe_spill_concurrent_deltas()?;
        let cur_cap = consumer.fair_budget(MIN_JSON_SCAN_BYTES).min(spill_cap);
        let chunk = cursor.next_chunk(batch_rows)?;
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
                for (j, row_id) in batch.row_ids.iter().enumerate() {
                    let val = col.get(j);
                    delta.apply_row_change(
                        at_ts,
                        &JsonRowChange {
                            row_id: row_id.sequence,
                            old: None,
                            new: Some(PreparedJsonKeySet::from_value(&val)),
                        },
                    );
                }
            }
        }
        let est = delta.approx_bytes();
        if est >= cur_cap || !mem_guard.try_resize(est) {
            delta.min_ts = at_ts;
            delta.max_ts = at_ts;
            mem_guard.clear();
            spill.spill_delta(delta)?;
        }
        if !chunk.more {
            break;
        }
    }
    mem_guard.clear();
    Ok(())
}

impl EngineInner {
    /// Commits `CREATE INDEX ... USING BITMAP (json_col)` via the unified segmented-index
    /// creation path (`ADR-0107`).
    pub(crate) fn create_json_bitmap_index_inner(
        &self,
        name: &str,
        table: TableId,
        column: ColumnId,
    ) -> Result<(IndexId, Timestamp)> {
        self.create_seg_index_inner(
            &self.json_bitmaps,
            table,
            "create_json_bitmap_index",
            |id, _| (IndexDef::json_bitmap(id, name, table, column), column),
        )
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
        let mut iter = self.state.overlay.table_iter(table)?;
        while let Some((id, op)) = iter.next_entry()? {
            record(id, &op)?;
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
    fn load_covered_json_bitmap_snapshot(
        &self,
        index: IndexId,
        table: TableId,
        staged_dropped: bool,
    ) -> Result<Arc<JsonBitmapSnapshot>> {
        let read_ts = self.snapshot.read_ts;
        let not_covered = || Error::NotCovered {
            table,
            requested: read_ts,
            coverage: None,
        };
        if staged_dropped || self.is_staged_index(index) {
            return Err(not_covered());
        }
        let live = self
            .engine
            .json_bitmaps
            .get(index)
            .ok_or_else(not_covered)?;
        let snap = live.load_snapshot().ok_or_else(not_covered)?;
        if !snap.covers(read_ts) {
            return Err(not_covered());
        }
        Ok(snap)
    }

    fn for_each_recheck_json_row(
        &self,
        table: TableId,
        col: ColumnId,
        to_fetch: &Candidates,
        mut on_row: impl FnMut(RowId, Value),
    ) -> Result<usize> {
        if to_fetch.is_empty() {
            return Ok(0);
        }
        let read_ts = self.snapshot.read_ts;
        let table_def = self.table_def_unguarded(table)?;
        let authority = self.reader_of(table);
        let mut chunk = Vec::with_capacity(4_096.min(to_fetch.len() as usize));
        let mut iter = to_fetch.iter();
        let mut rows_fetched = 0usize;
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
                    reason: "projected multi_get did not return column batch".to_owned(),
                })?;
            rows_fetched = rows_fetched.saturating_add(batch.row_ids.len());
            for (r, &row_id) in batch.row_ids.iter().enumerate() {
                on_row(row_id, batch.columns[0].get(r));
            }
        }
        Ok(rows_fetched)
    }

    fn resolve_json_bitmap_meta(&self, index: IndexId) -> Result<(TableId, ColumnId, bool)> {
        let version = self.effective_catalog_version();
        let cat = &self.catalog_view().catalog;
        let def = cat.index_def(version, index)?;
        let Some(col) = def.json_bitmap_column() else {
            return Err(Error::InvalidQuery {
                message: format!("index {:?} is not a JSON bitmap index", def.name),
            });
        };
        Ok((def.table, col, cat.index_dropped(version, index)))
    }

    /// Evaluates a conjunction of JSON path predicates over `index` at `self`'s MVCC snapshot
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
        let (table, col, staged_dropped) = self.resolve_json_bitmap_meta(index)?;
        let read_ts = self.snapshot.read_ts;
        self.guarded(Some(table), || {
            let snap = self.load_covered_json_bitmap_snapshot(index, table, staged_dropped)?;
            let (own_bm, own_map) = self.own_json_writes(table, col)?;
            let dirty = snap.dirty_after(read_ts);

            let res = self.statement();
            let mut uncertain = Candidates::new();
            let mut acc: Option<Candidates> = None;
            for pred in preds {
                let (h, u) = match pred {
                    JsonBitmapPred::Values { path, values } => {
                        snap.match_values(path, values, res.get())?
                    }
                    JsonBitmapPred::Range {
                        path,
                        target_type,
                        range,
                    } => snap.match_range(path, *target_type, range, res.get())?,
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
                let matches_all = |val: &Value| {
                    preds.iter().all(|p| match p {
                        JsonBitmapPred::Values { path, values } => {
                            match_json_values_row(val, path, values)
                        }
                        JsonBitmapPred::Range {
                            path,
                            target_type,
                            range,
                        } => match_json_range_row(val, path, *target_type, range),
                    })
                };
                hits.and_not_assign(&recheck);
                let to_fetch = recheck.and_not(&own_bm);
                self.for_each_recheck_json_row(table, col, &to_fetch, |row_id, val| {
                    if matches_all(&val) {
                        hits.insert(row_id.sequence);
                    }
                })?;
                for (seq, opt_val) in own_map {
                    if let Some(val) = opt_val
                        && matches_all(&val)
                    {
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
        let (table, col, staged_dropped) = self.resolve_json_bitmap_meta(index)?;
        let read_ts = self.snapshot.read_ts;
        self.guarded(Some(table), || {
            let snap = self.load_covered_json_bitmap_snapshot(index, table, staged_dropped)?;
            let (own_bm, own_map) = self.own_json_writes(table, col)?;
            let dirty = snap.dirty_after(read_ts);
            let res = self.statement();

            let mut uncertain = Candidates::new();
            let mut range_bms: Vec<Candidates> = Vec::with_capacity(ranges.len());
            for (path, ty, range) in ranges {
                let (h, u) = snap.match_range(path, *ty, range, res.get())?;
                uncertain.or_assign(&u);
                range_bms.push(h);
            }
            let mut sel_bms: Vec<Candidates> = Vec::with_capacity(selections.len());
            for (path, values) in selections {
                let (h, u) = snap.match_values(path, values, res.get())?;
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
                    snap.clean_path_counts(path, &dense, res.get())?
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
                rows_fetched =
                    self.for_each_recheck_json_row(table, col, &to_fetch, |_, val| eval_row(&val))?;
                for (seq, opt_val) in own_map {
                    if recheck.contains(seq)
                        && let Some(val) = opt_val
                    {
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

    /// Computes exact SQL `GROUP BY` counts for one JSON path extraction (`JSON_TEXT` / `->>`,
    /// `JSON_INT`, `JSON_BOOL`) over a covered JSON-path bitmap index, preserving exact SQL `NULL`
    /// groups, MVCC visibility, uncommitted writes, and non-scalar overflow rechecks.
    ///
    /// Returns `Ok(None)` when the index does not cover the snapshot or when `target` is
    /// `DataType::Text` on a path containing `Float64` scalars (whose JSON source spelling can
    /// differ from `f64::to_string`).
    ///
    /// # Errors
    ///
    /// `UnknownIndex`, `InvalidQuery`, `SnapshotTooOld`, or storage read errors.
    #[allow(clippy::too_many_arguments)]
    pub fn json_bitmap_sql_group_counts(
        &self,
        index: IndexId,
        base: Option<&Candidates>,
        base_not: Option<&Candidates>,
        ranges: &[(String, DataType, ValueRange)],
        selections: &[(String, Vec<Value>)],
        path: &str,
        target: DataType,
    ) -> Result<Option<Vec<(Value, usize)>>> {
        if !matches!(target, DataType::Text | DataType::Int64 | DataType::Bool) {
            return Ok(None);
        }
        let (table, col, staged_dropped) = self.resolve_json_bitmap_meta(index)?;
        let read_ts = self.snapshot.read_ts;
        self.guarded(Some(table), || {
            let snap = match self.load_covered_json_bitmap_snapshot(index, table, staged_dropped) {
                Ok(s) => s,
                Err(Error::NotCovered { .. }) => return Ok(None),
                Err(e) => return Err(e),
            };
            // Avoid float text-formatting drift (`1.0` vs `1`) when grouping as text.
            if target == DataType::Text && snap.path_has_float(path) {
                return Ok(None);
            }
            let (own_bm, own_map) = self.own_json_writes(table, col)?;
            let dirty = snap.dirty_after(read_ts);
            let res = self.statement();

            let mut uncertain = Candidates::new();
            let mut range_bms: Vec<Candidates> = Vec::with_capacity(ranges.len());
            for (p, ty, range) in ranges {
                let (h, u) = snap.match_range(p, *ty, range, res.get())?;
                uncertain.or_assign(&u);
                range_bms.push(h);
            }
            let mut sel_bms: Vec<Candidates> = Vec::with_capacity(selections.len());
            for (p, values) in selections {
                let (h, u) = snap.match_values(p, values, res.get())?;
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

            let path_u = snap.path_uncertain_at_upper(path)?;
            if !path_u.is_empty() {
                uncertain.or_assign(&path_u.and(&live_or_base));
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
            for sbm in &sel_bms {
                clean_base = clean_base.and(sbm);
            }

            let clean_matched = usize::try_from(clean_base.len()).unwrap_or(usize::MAX);
            let mut groups: BTreeMap<Value, usize> = BTreeMap::new();
            if clean_matched > 0 {
                let dense = DenseCandidates::new(&clean_base);
                let raw_counts = snap.clean_path_counts(path, &dense, res.get())?;
                let mut accounted = 0usize;
                for (val, cnt) in raw_counts {
                    if cnt == 0 {
                        continue;
                    }
                    accounted = accounted.saturating_add(cnt);
                    let out_v = rizzdb_core::coerce_shredded_scalar(&val, target);
                    *groups.entry(out_v).or_default() += cnt;
                }
                if clean_matched > accounted {
                    *groups.entry(Value::Null).or_default() += clean_matched - accounted;
                }
            }

            if !recheck.is_empty() {
                let mut eval_row = |val: &Value| {
                    for (p, ty, range) in ranges {
                        if !match_json_range_row(val, p, *ty, range) {
                            return;
                        }
                    }
                    for (p, vals) in selections {
                        if !match_json_values_row(val, p, vals) {
                            return;
                        }
                    }
                    let out_v = match val {
                        Value::Json(j) => {
                            rizzdb_core::json_extract_typed(j, path, target).unwrap_or(Value::Null)
                        }
                        _ => Value::Null,
                    };
                    *groups.entry(out_v).or_default() += 1;
                };

                let to_fetch = recheck.and_not(&own_bm);
                self.for_each_recheck_json_row(table, col, &to_fetch, |_, val| eval_row(&val))?;
                for (seq, opt_val) in own_map {
                    if recheck.contains(seq)
                        && let Some(val) = opt_val
                    {
                        eval_row(&val);
                    }
                }
            }

            Ok(Some(groups.into_iter().filter(|(_, n)| *n > 0).collect()))
        })
    }
}
