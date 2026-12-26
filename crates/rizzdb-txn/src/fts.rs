//! Full-Text Search `SegmentFamily` adapter, parallel/spilling base builder, and 64-bit MVCC
//! BM25 query evaluator (`ADR-0107`, `ADR-0083`, `ADR-0046`).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use rizzdb_core::{
    Column, ColumnId, ColumnVec, Error, IndexDef, IndexId, IndexKind, Json, Result, Row, RowId,
    TableDef, TableId, Timestamp, Value,
};
use rizzdb_index::fts::{FtsInsertScratch, PreparedFtsDoc};
use rizzdb_index::pbitmap::Candidates;
use rizzdb_index::segment::cache::SegmentCache;
use rizzdb_index::segment::fulltext::{
    FtsBulkBuilder64, FtsDelta, FtsRowChange, FtsSegmentExpect, FtsSegmentReader, FtsSnapshot,
    ScatteredFtsShard64, flush_fts_delta_to_segment, merge_fts_segments,
    merge_fts_segments_with_sync, write_fts_bulk_to_segment, write_fts_scattered_to_segment,
};
use rizzdb_log::Vfs;
use rizzdb_log::checkpoint::RetireQueue;
use rizzdb_log::files::FileId;
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};

use crate::seg_store::{
    BuildContext, CapturedSegmentIndex, DEFAULT_MAX_DELTA_BYTES, LiveSegmentIndex,
    PreparedSegCommit, RecoveredSegLive, SegmentFamily, SegmentedIndexStore,
    StagedSegmentCheckpoint, alloc_segment_file_id, remove_seg_file,
};
use crate::table::{LsmStorage, Projection, RowIdRange, TableReader};
use crate::txn::WriteOp;
use crate::{Engine, EngineInner, Executor};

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
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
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

/// [`SegmentFamily`] implementation for `IndexKind::Fulltext` (`ADR-0107`).
#[derive(Debug)]
pub(crate) struct FtsFamily;

pub(crate) type FtsStore = SegmentedIndexStore<FtsFamily>;
pub(crate) type LiveFts = LiveSegmentIndex<FtsFamily>;
pub(crate) type PreparedFtsCommit = PreparedSegCommit<FtsFamily>;
pub(crate) type CapturedFtsIndex = CapturedSegmentIndex<FtsFamily>;
pub(crate) type StagedFtsCheckpoint = StagedSegmentCheckpoint<FtsFamily>;
pub(crate) type RecoveredFtsLive = RecoveredSegLive<FtsFamily>;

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
/// `columns[1..]` = body).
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

impl FtsStore {
    /// Prepares full-text deltas for one ready FTS index using `snap.doc_lens_at_upper_sorted`
    /// instead of reading old text columns from LSM storage and re-tokenizing them.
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
                    if patch_cols.iter().any(|c| ix.spec.contains(c)) {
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
                    extract_title_body_into(row, def, &ix.spec, &mut new_title, &mut new_body);
                    let doc = PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                    changes.push(FtsRowChange {
                        row_id: rid.sequence,
                        old_doc_len: None,
                        new_doc: Some(doc),
                    });
                }
                WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                    if let WriteOp::Patch(_, patch_cols, ..) = op
                        && !patch_cols.iter().any(|c| ix.spec.contains(c))
                    {
                        continue;
                    }
                    let old_dl = old_dls[old_cursor];
                    old_cursor += 1;
                    extract_title_body_into(row, def, &ix.spec, &mut new_title, &mut new_body);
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
            prepared.by_index.push((ix.def.id, changes, ()));
        }
        Ok(())
    }
}

impl SegmentFamily for FtsFamily {
    const FAMILY: IndexSegmentFamily = IndexSegmentFamily::Fulltext;
    const INSTALL_ERR_PROBE: &'static str = "fts.install_edit_retire_queue";

    type Spec = Vec<ColumnId>;
    type Delta = FtsDelta;
    type Reader = FtsSegmentReader;
    type Snapshot = FtsSnapshot;
    type RowChange = FtsRowChange;
    type ChangeMeta = ();
    type PrebuiltMeta = ();
    type Metrics = ();

    fn empty_delta(_spec: &Self::Spec) -> Self::Delta {
        FtsDelta::empty()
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
        delta.deleted.is_empty()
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
        columns: &Self::Spec,
        base: Option<Arc<Self::Reader>>,
        deltas: Vec<Arc<Self::Reader>>,
        frozen: Vec<Arc<Self::Delta>>,
        active: Self::Delta,
        lower: Timestamp,
        upper: Timestamp,
    ) -> Self::Snapshot {
        FtsSnapshot {
            index: def.id,
            table: def.table,
            columns: columns.clone(),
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

    fn reader_metadata_bytes(reader: &Self::Reader) -> u64 {
        reader.meta().memory_bytes()
    }

    fn reader_defer_retire(reader: &Self::Reader, queue: RetireQueue) {
        reader.defer_retire(queue);
    }

    fn open_reader(
        vfs: &dyn Vfs,
        def: &IndexDef,
        columns: &Self::Spec,
        seg_ref: &IndexSegmentRef,
        cache: Arc<dyn SegmentCache>,
    ) -> Result<Self::Reader> {
        let expect = FtsSegmentExpect {
            index: def.id,
            table: def.table,
            columns: columns.clone(),
            is_base: seg_ref.is_base,
        };
        FtsSegmentReader::open(vfs, seg_ref, &expect, cache)
    }

    fn open_reader_uncached(
        vfs: &dyn Vfs,
        def: &IndexDef,
        columns: &Self::Spec,
        seg_ref: &IndexSegmentRef,
        memory: Arc<rizzdb_core::MemoryManager>,
    ) -> Result<Self::Reader> {
        let expect = FtsSegmentExpect {
            index: def.id,
            table: def.table,
            columns: columns.clone(),
            is_base: seg_ref.is_base,
        };
        FtsSegmentReader::open_uncached(vfs, seg_ref, &expect, memory)
    }

    fn flush_delta(
        vfs: &dyn Vfs,
        file_id: FileId,
        def: &IndexDef,
        columns: &Self::Spec,
        delta: &Self::Delta,
        as_base: bool,
        prev_lower: Timestamp,
        version_horizon: Timestamp,
    ) -> Result<IndexSegmentRef> {
        flush_fts_delta_to_segment(
            vfs,
            file_id,
            def.id,
            def.table,
            columns,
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
        columns: &Self::Spec,
        base: Option<&Self::Reader>,
        deltas: &[Arc<Self::Reader>],
        as_base: bool,
        version_horizon: Timestamp,
    ) -> Result<(IndexSegmentRef, Timestamp)> {
        let seg_ref = merge_fts_segments(
            vfs,
            file_id,
            def.id,
            def.table,
            columns,
            base,
            deltas,
            as_base,
            version_horizon,
        )?;
        Ok((seg_ref, version_horizon))
    }

    fn spec_from_def(def: &IndexDef, _table_def: &TableDef) -> Option<Self::Spec> {
        match &def.kind {
            IndexKind::Fulltext { columns } => Some(columns.clone()),
            _ => None,
        }
    }

    fn indexed_columns(_def: &IndexDef, columns: &Self::Spec) -> Vec<ColumnId> {
        let mut cols = columns.clone();
        cols.sort_unstable();
        cols.dedup();
        cols
    }

    fn prepare_index_ops(
        _def: &IndexDef,
        columns: &Self::Spec,
        table_def: &TableDef,
        ops: &[(RowId, &WriteOp)],
        proj_cols: &[ColumnId],
        old_by_row: &BTreeMap<RowId, Vec<Value>>,
    ) -> (Vec<Self::RowChange>, Self::ChangeMeta) {
        let col_indices: Option<Vec<usize>> = columns
            .iter()
            .map(|c| proj_cols.binary_search(c).ok())
            .collect();
        let mut old_title = String::new();
        let mut old_body = String::new();
        let mut new_title = String::new();
        let mut new_body = String::new();
        let mut scratch = FtsInsertScratch::default();
        let mut changes = Vec::with_capacity(ops.len());

        for &(rid, op) in ops {
            match op {
                WriteOp::Insert(row) => {
                    extract_title_body_into(row, table_def, columns, &mut new_title, &mut new_body);
                    let doc = PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                    changes.push(FtsRowChange {
                        row_id: rid.sequence,
                        old_doc_len: None,
                        new_doc: Some(doc),
                    });
                }
                WriteOp::Update(row, _) | WriteOp::Patch(row, ..) => {
                    if let WriteOp::Patch(_, patch_cols, ..) = op
                        && !patch_cols.iter().any(|c| columns.contains(c))
                    {
                        continue;
                    }
                    extract_title_body_into(row, table_def, columns, &mut new_title, &mut new_body);
                    if let Some(vals) = old_by_row.get(&rid) {
                        let idxs = col_indices.as_deref().expect("fts column in projection");
                        extract_title_body_from_slice(vals, idxs, &mut old_title, &mut old_body);
                        if old_title == new_title && old_body == new_body {
                            continue;
                        }
                        let old_dl =
                            PreparedFtsDoc::doc_len_of_text(&old_title, &old_body, &mut scratch);
                        let doc = PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                        changes.push(FtsRowChange {
                            row_id: rid.sequence,
                            old_doc_len: Some(old_dl),
                            new_doc: Some(doc),
                        });
                    } else {
                        let doc = PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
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
                    let idxs = col_indices.as_deref().expect("fts column in projection");
                    extract_title_body_from_slice(vals, idxs, &mut old_title, &mut old_body);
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
        (changes, ())
    }

    fn build_base_segment(
        def: &IndexDef,
        columns: &Self::Spec,
        table_def: &TableDef,
        reader: &dyn TableReader,
        lsm_storage: Option<&LsmStorage>,
        executor: Option<&dyn Executor>,
        at_ts: Timestamp,
        ctx: &BuildContext<'_>,
    ) -> Result<Option<Arc<Self::Reader>>> {
        let (unique_cols, pos_to_col) = dedup_fts_columns(columns);
        let unique_slots: Vec<usize> = unique_cols.iter().map(|c| c.index()).collect();

        // Route both parallel clean-run waves and the fallback row-scan builder through the
        // engine's `MemoryManager` (`MaintenanceRecovery`, `ADR-0113`) so concurrent base builds
        // share RAM fairly and stay strictly bounded under tight engine budgets.
        const MIN_FTS_WAVE_BYTES: u64 = 64 * 1024;
        let max_wave_cap = ctx
            .max_delta_bytes
            .saturating_mul(16)
            .clamp(MIN_FTS_WAVE_BYTES, 96 * 1024 * 1024);
        let (consumer, _) = ctx.maintenance_budget(max_wave_cap, MIN_FTS_WAVE_BYTES);
        if let Some(lsm) = lsm_storage
            && let Some(runs) = lsm.clean_column_runs_at(at_ts, &unique_slots)
            && unique_slots.iter().all(|&s| u16::try_from(s).is_ok())
        {
            let mut remaining: Vec<(Arc<rizzdb_lsm::RunHandle>, usize)> = Vec::new();
            for run in runs {
                for g_idx in 0..run.group_count() {
                    remaining.push((Arc::clone(&run), g_idx));
                }
            }
            if remaining.is_empty() {
                return Ok(None);
            }
            let workers = executor.map_or(0, Executor::concurrent_workers);
            let max_workers = if workers >= 1 {
                (1 + workers).min(8)
            } else {
                1
            };
            let mut spill = DisjointFtsSpill::new(
                ctx.vfs,
                ctx.manifest,
                def,
                columns,
                at_ts,
                ctx.cache.memory(),
            );
            let mut cursor_idx = 0usize;
            let mut overflow_groups: Vec<(Arc<rizzdb_lsm::RunHandle>, usize)> = Vec::new();
            let mut groups_per_worker: usize = 8;

            while cursor_idx < remaining.len() || !overflow_groups.is_empty() {
                ctx.check_closing()?;
                ctx.maybe_spill_concurrent_deltas()?;

                let (wave_budget, _wave_guard) =
                    ctx.reserve_build_wave(&consumer, max_wave_cap, MIN_FTS_WAVE_BYTES);
                let budget_workers =
                    (wave_budget / (MIN_FTS_WAVE_BYTES as usize)).clamp(1, max_workers);
                if wave_budget <= 256 * 1024 {
                    groups_per_worker = groups_per_worker.min(2);
                }

                let mut wave_input: Vec<(Arc<rizzdb_lsm::RunHandle>, usize)> = Vec::new();
                if !overflow_groups.is_empty() {
                    wave_input.append(&mut overflow_groups);
                }
                let max_wave = groups_per_worker.saturating_mul(budget_workers).max(1);
                if wave_input.len() < max_wave && cursor_idx < remaining.len() {
                    let take = (max_wave - wave_input.len()).min(remaining.len() - cursor_idx);
                    wave_input.extend_from_slice(&remaining[cursor_idx..cursor_idx + take]);
                    cursor_idx += take;
                }
                if wave_input.is_empty() {
                    break;
                }

                let num_shards = budget_workers.min(wave_input.len()).max(1);
                let per_shard_budget = (wave_budget / num_shards).max(MIN_FTS_WAVE_BYTES as usize);
                let wave_len = wave_input.len();
                let mut tasks = Vec::with_capacity(num_shards);
                let mut slices: Vec<Vec<(Arc<rizzdb_lsm::RunHandle>, usize)>> =
                    Vec::with_capacity(num_shards);
                for s in 0..num_shards {
                    let start = (s * wave_len) / num_shards;
                    let end = ((s + 1) * wave_len) / num_shards;
                    let slice = wave_input[start..end].to_vec();
                    slices.push(slice.clone());
                    let slots = unique_slots.clone();
                    let p2c = pos_to_col.clone();
                    tasks.push(move || {
                        build_fts_wave_from_groups64(&slice, &slots, &p2c, per_shard_budget)
                    });
                }

                let results =
                    crate::executor::run_parallel(executor, crate::TaskName::Build(def.id), tasks)?;

                let mut non_empty_shards: Vec<ScatteredFtsShard64> =
                    Vec::with_capacity(results.len());
                let mut total_consumed_groups = 0usize;
                let mut total_bytes = 0usize;
                for ((shard, consumed, est_bytes), slice) in results.into_iter().zip(slices) {
                    total_consumed_groups += consumed;
                    total_bytes = total_bytes.saturating_add(est_bytes);
                    if consumed < slice.len() {
                        overflow_groups.extend_from_slice(&slice[consumed..]);
                    }
                    if !shard.is_empty() {
                        non_empty_shards.push(shard);
                    }
                }
                if total_consumed_groups > 0 && total_bytes > 0 {
                    let avg_per_group = (total_bytes / total_consumed_groups).max(4096);
                    groups_per_worker = (per_shard_budget / avg_per_group).clamp(1, 64);
                }

                let is_final_wave = cursor_idx >= remaining.len() && overflow_groups.is_empty();
                if is_final_wave && spill.is_empty() && non_empty_shards.len() == 1 {
                    let shard = non_empty_shards.pop().expect("len 1");
                    let fid = alloc_segment_file_id(ctx.manifest)?;
                    let base_ref = match write_fts_scattered_to_segment(
                        ctx.vfs, fid, def.id, def.table, columns, shard, true, at_ts, true,
                    ) {
                        Ok(r) => r,
                        Err(e) => {
                            remove_seg_file(ctx.vfs, fid);
                            return Err(e);
                        }
                    };
                    drop(_wave_guard);
                    return crate::seg_store::finish_base_segment_reader::<Self>(
                        ctx, def, columns, base_ref,
                    );
                }
                for shard in non_empty_shards {
                    spill.push_scattered(shard)?;
                }
                drop(_wave_guard);
            }

            if spill.is_empty() {
                return Ok(None);
            }
            let base_ref = spill.finish_base()?;
            return crate::seg_store::finish_base_segment_reader::<Self>(
                ctx, def, columns, base_ref,
            );
        }

        // General memory-bounded spilling scan (used for row-primary tables or non-clean L0 runs).
        let max_scan_cap = ctx.max_delta_bytes.max(MIN_FTS_DELTA_BYTES);
        let mut builder = FtsBulkBuilder64::new();
        let mut mem_guard = rizzdb_core::MemoryGuard::empty(
            ctx.cache.memory(),
            rizzdb_core::MemoryClass::MaintenanceRecovery,
        );
        let mut spill = DisjointFtsSpill::new(
            ctx.vfs,
            ctx.manifest,
            def,
            columns,
            at_ts,
            ctx.cache.memory(),
        );

        let mut cursor = reader.scan(
            at_ts,
            crate::table::ScanRequest::columns(RowIdRange::all(), table_def, &unique_cols, &[]),
        )?;
        let mut title = String::new();
        let mut body = String::new();
        loop {
            ctx.check_closing()?;
            ctx.maybe_spill_concurrent_deltas()?;
            let spill_cap = consumer.fair_budget(MIN_FTS_WAVE_BYTES).min(max_scan_cap) as usize;
            let chunk = cursor.next_chunk(4_096)?;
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
                let est = builder.estimated_bytes();
                let over_budget = est >= spill_cap || !mem_guard.try_resize(est as u64);
                if over_budget && !builder.is_empty() {
                    let full = std::mem::take(&mut builder);
                    mem_guard.clear();
                    spill.push_scattered(full.into_scattered_shard())?;
                }
            }
            if !chunk.more {
                break;
            }
        }
        mem_guard.clear();

        if builder.is_empty() && spill.is_empty() {
            return Ok(None);
        }

        let base_ref = if spill.is_empty() {
            let fid = alloc_segment_file_id(ctx.manifest)?;
            match write_fts_bulk_to_segment(
                ctx.vfs, fid, def.id, def.table, columns, builder, true, at_ts, true,
            ) {
                Ok(r) => r,
                Err(e) => {
                    remove_seg_file(ctx.vfs, fid);
                    return Err(e);
                }
            }
        } else {
            if !builder.is_empty() {
                spill.push_scattered(builder.into_scattered_shard())?;
            }
            spill.finish_base()?
        };

        crate::seg_store::finish_base_segment_reader::<Self>(ctx, def, columns, base_ref)
    }

    fn extract_recovery_change(
        _def: &IndexDef,
        columns: &Self::Spec,
        row_id: RowId,
        proj_cols: &[ColumnId],
        old_vals: Option<&[Value]>,
        new_vals: Option<&[Value]>,
    ) -> Option<Self::RowChange> {
        let col_indices: Vec<usize> = columns
            .iter()
            .map(|c| {
                proj_cols
                    .binary_search(c)
                    .expect("fts column in projection")
            })
            .collect();
        let mut old_title = String::new();
        let mut old_body = String::new();
        let mut new_title = String::new();
        let mut new_body = String::new();
        let mut scratch = FtsInsertScratch::default();

        match (old_vals, new_vals) {
            (None, Some(nv)) => {
                extract_title_body_from_slice(nv, &col_indices, &mut new_title, &mut new_body);
                let doc = PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                Some(FtsRowChange {
                    row_id: row_id.sequence,
                    old_doc_len: None,
                    new_doc: Some(doc),
                })
            }
            (Some(ov), Some(nv)) => {
                extract_title_body_from_slice(ov, &col_indices, &mut old_title, &mut old_body);
                extract_title_body_from_slice(nv, &col_indices, &mut new_title, &mut new_body);
                if old_title == new_title && old_body == new_body {
                    return None;
                }
                let old_dl = PreparedFtsDoc::doc_len_of_text(&old_title, &old_body, &mut scratch);
                let doc = PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                Some(FtsRowChange {
                    row_id: row_id.sequence,
                    old_doc_len: Some(old_dl),
                    new_doc: Some(doc),
                })
            }
            (Some(ov), None) => {
                extract_title_body_from_slice(ov, &col_indices, &mut old_title, &mut old_body);
                let old_dl = PreparedFtsDoc::doc_len_of_text(&old_title, &old_body, &mut scratch);
                Some(FtsRowChange {
                    row_id: row_id.sequence,
                    old_doc_len: Some(old_dl),
                    new_doc: None,
                })
            }
            (None, None) => None,
        }
    }

    fn min_delta_bytes() -> u64 {
        MIN_FTS_DELTA_BYTES
    }
}

// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
struct DictTerms64 {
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

/// RAII manager for disjoint temporary FTS base-build `.seg` files (`sync = false` on temporary
/// spills and tier merges, `sync = true` on final base, `disjoint = true` to skip overwrite masks).
// mem-bounded: O(levels), O(runs), or O(segments) storage and index metadata
struct DisjointFtsSpill<'a> {
    vfs: &'a dyn Vfs,
    manifest: &'a rizzdb_sync::sync::EngineMutex<rizzdb_log::checkpoint::Checkpointer>,
    def: &'a IndexDef,
    columns: &'a [ColumnId],
    at_ts: Timestamp,
    memory: Arc<rizzdb_core::MemoryManager>,
    segs: Vec<(IndexSegmentRef, Arc<FtsSegmentReader>)>,
}

impl<'a> DisjointFtsSpill<'a> {
    const FANIN: usize = 8;

    fn new(
        vfs: &'a dyn Vfs,
        manifest: &'a rizzdb_sync::sync::EngineMutex<rizzdb_log::checkpoint::Checkpointer>,
        def: &'a IndexDef,
        columns: &'a [ColumnId],
        at_ts: Timestamp,
        memory: Arc<rizzdb_core::MemoryManager>,
    ) -> Self {
        Self {
            vfs,
            manifest,
            def,
            columns,
            at_ts,
            memory,
            segs: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.segs.is_empty()
    }

    fn push_scattered(&mut self, shard: ScatteredFtsShard64) -> Result<()> {
        if shard.is_empty() {
            return Ok(());
        }
        let fid = alloc_segment_file_id(self.manifest)?;
        let seg_ref = match write_fts_scattered_to_segment(
            self.vfs,
            fid,
            self.def.id,
            self.def.table,
            self.columns,
            shard,
            false,
            self.at_ts,
            false,
        ) {
            Ok(r) => r,
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                return Err(e);
            }
        };
        let reader = match FtsFamily::open_reader_uncached(
            self.vfs,
            self.def,
            &self.columns.to_vec(),
            &seg_ref,
            Arc::clone(&self.memory),
        ) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                return Err(e);
            }
        };
        self.segs.push((seg_ref, reader));
        if self.segs.len() >= Self::FANIN {
            self.compact_tier()?;
        }
        Ok(())
    }

    fn compact_tier(&mut self) -> Result<()> {
        let count = Self::FANIN.min(self.segs.len());
        if count < 2 {
            return Ok(());
        }
        let readers: Vec<Arc<FtsSegmentReader>> = self.segs[..count]
            .iter()
            .map(|(_, r)| Arc::clone(r))
            .collect();
        let fid = alloc_segment_file_id(self.manifest)?;
        let merged_ref = match merge_fts_segments_with_sync(
            self.vfs,
            fid,
            self.def.id,
            self.def.table,
            self.columns,
            None,
            &readers,
            false,
            self.at_ts,
            false,
            true,
        ) {
            Ok(r) => r,
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                return Err(e);
            }
        };
        let merged_reader = match FtsFamily::open_reader_uncached(
            self.vfs,
            self.def,
            &self.columns.to_vec(),
            &merged_ref,
            Arc::clone(&self.memory),
        ) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                return Err(e);
            }
        };
        drop(readers);
        for (seg, r) in self.segs.drain(..count) {
            drop(r);
            remove_seg_file(self.vfs, seg.file.id);
        }
        self.segs.insert(0, (merged_ref, merged_reader));
        Ok(())
    }

    fn finish_base(mut self) -> Result<IndexSegmentRef> {
        let readers: Vec<Arc<FtsSegmentReader>> =
            self.segs.iter().map(|(_, r)| Arc::clone(r)).collect();
        let fid = alloc_segment_file_id(self.manifest)?;
        let merged = merge_fts_segments_with_sync(
            self.vfs,
            fid,
            self.def.id,
            self.def.table,
            self.columns,
            None,
            &readers,
            true,
            self.at_ts,
            true,
            true,
        );
        drop(readers);
        for (seg, r) in self.segs.drain(..) {
            drop(r);
            remove_seg_file(self.vfs, seg.file.id);
        }
        match merged {
            Ok(r) => Ok(r),
            Err(e) => {
                remove_seg_file(self.vfs, fid);
                Err(e)
            }
        }
    }
}

impl Drop for DisjointFtsSpill<'_> {
    fn drop(&mut self) {
        for (seg, r) in self.segs.drain(..) {
            drop(r);
            remove_seg_file(self.vfs, seg.file.id);
        }
    }
}

fn build_fts_wave_from_groups64(
    groups: &[(Arc<rizzdb_lsm::RunHandle>, usize)],
    unique_slots: &[usize],
    pos_to_col: &[usize],
    max_build_bytes: usize,
) -> Result<(ScatteredFtsShard64, usize, usize)> {
    let mut builder = FtsBulkBuilder64::new();
    let mut doc_ids: Vec<u32> = Vec::new();
    let mut consumed = 0usize;
    for (idx, (run, g_idx)) in groups.iter().enumerate() {
        let dir = run.groups()?;
        let g = &dir[*g_idx];
        crate::lsm::clean_group_doc_ids(run, *g_idx, g, &mut doc_ids)?;
        if !doc_ids.is_empty() {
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
                        let col =
                            vc.decode_all_column()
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
        }
        consumed = idx + 1;
        if builder.estimated_bytes() >= max_build_bytes {
            break;
        }
    }
    let est_bytes = builder.estimated_bytes();
    Ok((builder.into_scattered_shard(), consumed, est_bytes))
}

impl EngineInner {
    /// Commits `CREATE FULLTEXT INDEX` via the unified segmented-index creation path (`ADR-0107`).
    pub(crate) fn create_fulltext_index_inner(
        &self,
        name: &str,
        table: TableId,
        columns: Vec<ColumnId>,
    ) -> Result<(IndexId, Timestamp)> {
        self.create_seg_index_inner(&self.fts, table, "create_fulltext_index", |id, _| {
            let def = IndexDef {
                id,
                name: name.to_owned(),
                table,
                kind: IndexKind::Fulltext {
                    columns: columns.clone(),
                },
            };
            (def, columns)
        })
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
        let mut iter = self.state.overlay.table_iter(table)?;
        while let Some((id, op)) = iter.next_entry()? {
            record(id, &op);
        }
        Ok((bm, map))
    }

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

    fn resolve_fts_index_by_id(&self, idx_id: IndexId) -> Result<(TableId, Vec<ColumnId>, String)> {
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
        Ok((def.table, def.fulltext_columns().to_vec(), def.name))
    }

    fn resolve_fts_index_by_name(
        &self,
        index_name: &str,
    ) -> Result<(IndexId, TableId, Vec<ColumnId>)> {
        let idx_id = self.index(index_name).ok_or_else(|| Error::InvalidQuery {
            message: format!("unknown fulltext index {index_name:?}"),
        })?;
        let (table, columns, _) = self.resolve_fts_index_by_id(idx_id)?;
        Ok((idx_id, table, columns))
    }

    /// Returns the exact number of live documents matching `term` in fulltext index `idx_id`
    /// using a quoted single-term exact query (no prefix or typo fallback).
    pub(crate) fn fts_exact_term_count_by_id(&self, idx_id: IndexId, term: &str) -> Result<u64> {
        let (table, columns, name) = self.resolve_fts_index_by_id(idx_id)?;
        let quoted = format!("\"{term}\"");
        self.guarded(Some(table), || {
            let table_def = self.table_def_unguarded(table)?;
            let (total_hits, _, _, used_typo_fallback) = self.fts_exec_snapshot(
                idx_id, table, &table_def, &columns, &quoted, None, 1, false, false,
            )?;
            if used_typo_fallback {
                return Err(Error::StorageCorrupted {
                    file: format!("index {name}"),
                    offset: 0,
                    reason: format!("quoted exact FTS query {quoted:?} triggered typo fallback"),
                });
            }
            Ok(total_hits)
        })
    }

    /// Executes a full-text search against `index_name`, returning the exact total hit count,
    /// matched document set and up to `limit` BM25-ranked rows visible at the snapshot.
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
        let (idx_id, table, columns) = self.resolve_fts_index_by_name(index_name)?;
        self.guarded(Some(table), || {
            let table_def = self.table_def_unguarded(table)?;
            let (total_hits, matched, top_docs, used_typo_fallback) = self.fts_exec_snapshot(
                idx_id, table, &table_def, &columns, query, within, limit, true, false,
            )?;

            let mut hits = FtsHits {
                total_hits,
                used_typo_fallback,
                table_def: Arc::unwrap_or_clone(table_def),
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
        let (idx_id, table, columns) = self.resolve_fts_index_by_name(index_name)?;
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
