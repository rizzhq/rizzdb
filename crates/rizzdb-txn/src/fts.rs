//! Full-Text Search `SegmentFamily` adapter, parallel/spilling base builder, and 64-bit MVCC
//! BM25 query evaluator (`docs/internals/indexes-and-segments.md`, `ADR-0083`, `docs/internals/indexes-and-segments.md`).

use rizzdb_core::FxMap;
use std::collections::BTreeMap;
use std::sync::Arc;

use rizzdb_core::{
    Column, ColumnId, ColumnVec, Error, IndexDef, IndexId, IndexKind, Json, Result, Row, RowId,
    TableDef, TableId, Timestamp, Value,
};
use rizzdb_index::fts::{FtsInsertScratch, PreparedFtsDoc};
use rizzdb_index::pbitmap::Candidates;
use rizzdb_index::segment::fulltext::{
    FtsBulkBuilder64, FtsDelta, FtsRowChange, FtsSegmentExpect, FtsSegmentReader, FtsSnapshot,
    ScatteredFtsShard64, flush_fts_delta_to_segment, merge_fts_segments,
    merge_fts_segments_with_sync, write_fts_bulk_to_segment, write_fts_scattered_to_segment,
};
use rizzdb_log::manifest::{IndexSegmentFamily, IndexSegmentRef};

use crate::seg_store::{
    BuildContext, CapturedSegmentIndex, LiveSegmentIndex, MIN_DERIVED_DELTA_BYTES,
    PreparedSegCommit, RecoveredSegLive, SegmentFamily, SegmentedIndexStore,
    StagedSegmentCheckpoint, TempSegSpill, collect_clean_run_groups, decode_run_chunk,
    finish_base_segment_reader, for_each_clean_group, run_clean_run_waves,
    scan_table_columns_bounded, write_single_base_segment,
};
use crate::table::{Projection, TableReader};
use crate::txn::WriteOp;
use crate::{Engine, EngineInner};

pub(crate) use crate::seg_store::derived_max_delta_bytes as fts_max_delta_bytes;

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

/// [`SegmentFamily`] implementation for `IndexKind::Fulltext` (`docs/internals/indexes-and-segments.md`).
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

/// Prepares full-text deltas for one ready FTS index using `snap.doc_lens_at_upper_sorted`
/// instead of reading old text columns from LSM storage and re-tokenizing them.
pub(crate) fn prepare_index_with_snapshot(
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

    fn make_snapshot(p: crate::seg_store::SnapshotParts<'_, Self>) -> Self::Snapshot {
        FtsSnapshot {
            index: p.def.id,
            table: p.def.table,
            columns: p.spec.clone(),
            base: p.base,
            deltas: p.deltas,
            frozen: p.frozen,
            active: p.active,
            lower: p.lower,
            upper: p.upper,
        }
    }

    fn open_reader(p: crate::seg_store::OpenSegParams<'_, Self>) -> Result<Self::Reader> {
        FtsSegmentReader::open(
            p.vfs,
            p.seg_ref,
            &FtsSegmentExpect {
                index: p.def.id,
                table: p.def.table,
                columns: p.spec.clone(),
                is_base: p.seg_ref.is_base,
            },
            p.cache,
        )
    }

    fn flush_delta(p: crate::seg_store::FlushSegParams<'_, Self>) -> Result<IndexSegmentRef> {
        flush_fts_delta_to_segment(
            p.vfs,
            p.file_id,
            p.def.id,
            p.def.table,
            p.spec,
            p.delta,
            p.as_base,
            p.prev_lower,
            p.version_horizon,
        )
    }

    fn merge_segments(
        p: crate::seg_store::MergeSegParams<'_, Self>,
    ) -> Result<(IndexSegmentRef, Timestamp)> {
        let seg_ref = merge_fts_segments(
            p.vfs,
            p.file_id,
            p.def.id,
            p.def.table,
            p.spec,
            p.base,
            p.deltas,
            p.as_base,
            p.version_horizon,
        )?;
        Ok((seg_ref, p.version_horizon))
    }

    fn merge_temp_segments(
        p: crate::seg_store::MergeSegParams<'_, Self>,
    ) -> Result<(IndexSegmentRef, Timestamp)> {
        debug_assert!(p.base.is_none());
        let seg_ref = merge_fts_segments_with_sync(
            p.vfs,
            p.file_id,
            p.def.id,
            p.def.table,
            p.spec,
            p.base,
            p.deltas,
            p.as_base,
            p.version_horizon,
            p.as_base,
            true,
        )?;
        Ok((seg_ref, p.version_horizon))
    }

    fn spec_from_def(def: &IndexDef, _table_def: &TableDef) -> Option<Self::Spec> {
        match &def.kind {
            IndexKind::Fulltext { columns } => Some(columns.clone()),
            _ => None,
        }
    }

    fn indexed_columns(_def: &IndexDef, columns: &Self::Spec) -> Vec<ColumnId> {
        columns.clone()
    }

    fn prepare_index_ops(
        _def: &IndexDef,
        columns: &Self::Spec,
        table_def: &TableDef,
        ops: &[(RowId, crate::seg_store::SegWriteOp<'_>)],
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
                crate::seg_store::SegWriteOp::Insert(row) => {
                    extract_title_body_into(row, table_def, columns, &mut new_title, &mut new_body);
                    let doc = PreparedFtsDoc::from_text(&new_title, &new_body, &mut scratch);
                    changes.push(FtsRowChange {
                        row_id: rid.sequence,
                        old_doc_len: None,
                        new_doc: Some(doc),
                    });
                }
                crate::seg_store::SegWriteOp::Update(row)
                | crate::seg_store::SegWriteOp::Patch(row, _) => {
                    if let crate::seg_store::SegWriteOp::Patch(_, patch_cols) = op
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
                crate::seg_store::SegWriteOp::Delete => {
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
                crate::seg_store::SegWriteOp::Cancelled => {}
            }
        }
        (changes, ())
    }

    fn build_base_segment(
        def: &IndexDef,
        columns: &Self::Spec,
        table_def: &TableDef,
        reader: &dyn TableReader,
        lsm_storage: Option<&rizzdb_store::LsmAuthority>,
        executor: Option<&dyn crate::seg_store::BuildExecutor>,
        at_ts: Timestamp,
        ctx: &BuildContext<'_>,
    ) -> Result<Option<Arc<Self::Reader>>> {
        let (unique_cols, pos_to_col) = dedup_fts_columns(columns);
        let unique_slots: Vec<usize> = unique_cols.iter().map(|c| c.index()).collect();
        let push_scattered = |spill: &mut TempSegSpill<'_, Self>, shard: ScatteredFtsShard64| {
            if shard.is_empty() {
                return Ok(());
            }
            spill.push_written(|vfs, fid| {
                write_fts_scattered_to_segment(
                    vfs, fid, def.id, def.table, columns, shard, false, at_ts, false,
                )
            })
        };

        // Route both parallel clean-run waves and the fallback row-scan builder through the
        // engine's `MemoryManager` (`MaintenanceRecovery`, `ADR-0113`) so concurrent base builds
        // share RAM fairly and stay strictly bounded under tight engine budgets.
        const MIN_FTS_WAVE_BYTES: u64 = 64 * 1024;
        let max_wave_cap = ctx
            .max_delta_bytes
            .saturating_mul(16)
            .clamp(MIN_FTS_WAVE_BYTES, 96 * 1024 * 1024);
        let (consumer, _) = ctx.maintenance_budget(max_wave_cap, MIN_FTS_WAVE_BYTES);
        if let Some(remaining) = collect_clean_run_groups(lsm_storage, at_ts, &unique_slots) {
            if remaining.is_empty() {
                return Ok(None);
            }
            let mut spill =
                TempSegSpill::<Self>::new(ctx.vfs, ctx.manifest, def, columns, at_ts, ctx.cache);
            let mut single_final: Option<ScatteredFtsShard64> = None;
            run_clean_run_waves(
                ctx,
                &consumer,
                executor,
                def.id,
                &remaining,
                max_wave_cap,
                MIN_FTS_WAVE_BYTES,
                |slice, per_shard_budget, closing| {
                    let slots = unique_slots.clone();
                    let p2c = pos_to_col.clone();
                    Box::new(move || {
                        let (shard, consumed, est) = build_fts_wave_from_groups64(
                            &slice,
                            &slots,
                            &p2c,
                            usize::try_from(per_shard_budget).unwrap_or(usize::MAX),
                            &*closing,
                        )?;
                        Ok((shard, consumed, est as u64))
                    })
                },
                |shards, is_final_wave| {
                    let mut non_empty: Vec<ScatteredFtsShard64> =
                        shards.into_iter().filter(|s| !s.is_empty()).collect();
                    if is_final_wave && spill.is_empty() && non_empty.len() == 1 {
                        single_final = non_empty.pop();
                        return Ok(());
                    }
                    for shard in non_empty {
                        ctx.check_closing()?;
                        push_scattered(&mut spill, shard)?;
                    }
                    Ok(())
                },
            )?;
            if let Some(shard) = single_final {
                let base_ref = write_single_base_segment(ctx, |vfs, fid| {
                    write_fts_scattered_to_segment(
                        vfs, fid, def.id, def.table, columns, shard, true, at_ts, true,
                    )
                })?;
                return finish_base_segment_reader::<Self>(ctx, def, columns, base_ref);
            }
            if spill.is_empty() {
                return Ok(None);
            }
            let base_ref = spill.finish_base()?;
            return finish_base_segment_reader::<Self>(ctx, def, columns, base_ref);
        }

        // General memory-bounded spilling scan (used for row-primary tables or non-clean L0 runs).
        let max_scan_cap = ctx.max_delta_bytes.max(MIN_DERIVED_DELTA_BYTES);
        let mut builder = FtsBulkBuilder64::new();
        let mut spill =
            TempSegSpill::<Self>::new(ctx.vfs, ctx.manifest, def, columns, at_ts, ctx.cache);
        let mut title = String::new();
        let mut body = String::new();
        scan_table_columns_bounded(
            ctx,
            &consumer,
            reader,
            table_def,
            &unique_cols,
            at_ts,
            4_096,
            MIN_FTS_WAVE_BYTES,
            max_scan_cap,
            |batch, cur_cap, mem_guard| {
                let spill_cap = cur_cap as usize;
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
                        let shard = full.into_scattered_shard();
                        let mut shard_opt = Some(shard);
                        spill.push_written(|vfs, fid| {
                            let res = write_fts_scattered_to_segment(
                                vfs,
                                fid,
                                def.id,
                                def.table,
                                columns,
                                shard_opt.take().expect("shard"),
                                false,
                                at_ts,
                                false,
                            );
                            mem_guard.clear();
                            res
                        })?;
                    }
                }
                Ok(())
            },
        )?;

        if builder.is_empty() && spill.is_empty() {
            return Ok(None);
        }

        // Keep the builder + counting-scatter postings + dictionary/block encode peak accounted
        // under `MaintenanceRecovery` until the builder is flushed and dropped.
        let mem = ctx.cache.memory();
        let finalize_est = (builder.estimated_bytes() as u64).saturating_mul(3);
        let finalize_cap =
            finalize_est.min(mem.remaining(rizzdb_core::MemoryClass::MaintenanceRecovery) / 2);
        let mut finalize_guard = (finalize_cap > 0)
            .then(|| mem.try_reserve(rizzdb_core::MemoryClass::MaintenanceRecovery, finalize_cap))
            .flatten();

        let base_ref = if spill.is_empty() {
            let res = write_single_base_segment(ctx, |vfs, fid| {
                write_fts_bulk_to_segment(
                    vfs, fid, def.id, def.table, columns, builder, true, at_ts, true,
                )
            })?;
            drop(finalize_guard.take());
            res
        } else {
            if !builder.is_empty() {
                let mut shard_opt = Some(builder.into_scattered_shard());
                spill.push_written(|vfs, fid| {
                    let res = write_fts_scattered_to_segment(
                        vfs,
                        fid,
                        def.id,
                        def.table,
                        columns,
                        shard_opt.take().expect("shard"),
                        false,
                        at_ts,
                        false,
                    );
                    drop(finalize_guard.take());
                    res
                })?;
            }
            drop(finalize_guard.take());
            spill.finish_base()?
        };

        finish_base_segment_reader::<Self>(ctx, def, columns, base_ref)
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
        MIN_DERIVED_DELTA_BYTES
    }
}

struct DictTerms64 {
    ranges: Vec<(u32, u32, u32)>,
    pool: Vec<(u32, u32)>,
}

impl DictTerms64 {
    const UNINIT: u32 = u32::MAX;

    fn new(n_codes: usize) -> Self {
        Self {
            // alloc-bounded: resident dictionary code count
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

fn build_fts_wave_from_groups64(
    groups: &[(Arc<rizzdb_lsm::RunHandle>, usize)],
    unique_slots: &[usize],
    pos_to_col: &[usize],
    max_build_bytes: usize,
    closing: &(dyn Fn() -> bool + Send + Sync),
) -> Result<(ScatteredFtsShard64, usize, usize)> {
    let mut builder = FtsBulkBuilder64::new();
    let consumed = for_each_clean_group(groups, closing, |run, g_idx, doc_ids| {
        if !doc_ids.is_empty() {
            let mut decoded: Vec<DecodedFtsCol64> = Vec::with_capacity(unique_slots.len());
            for &slot in unique_slots {
                let chunk =
                    run.chunk_for_scan(g_idx, rizzdb_lsm::group::ChunkId::Slot(slot as u16))?;
                let vc = chunk.slot();
                if let Some((subcols, residual)) = vc.shredded_parts() {
                    let mut text_refs: Vec<(&str, &rizzdb_lsm::encoding::ValueChunk)> = subcols
                        .iter()
                        .filter(|sc| sc.data_type == rizzdb_core::DataType::Text)
                        .map(|sc| (sc.path, sc.chunk))
                        .collect();
                    if residual.is_some() && !text_refs.is_empty() {
                        let col = decode_run_chunk(run, vc)?;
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
                            let col = decode_run_chunk(run, sc_chunk)?;
                            text_subcols.push(DecodedTextCol64::from_column(col));
                        }
                        let res_col = match residual {
                            Some(r) => Some(decode_run_chunk(run, r)?),
                            None => None,
                        };
                        decoded.push(DecodedFtsCol64::Shredded {
                            parent_q_idx,
                            text_subcols,
                            residual: res_col,
                        });
                    }
                } else {
                    let col = decode_run_chunk(run, vc)?;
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
        Ok(builder.estimated_bytes() >= max_build_bytes)
    })?;
    let est_bytes = builder.estimated_bytes();
    Ok((builder.into_scattered_shard(), consumed, est_bytes))
}

impl EngineInner {
    /// Commits `CREATE FULLTEXT INDEX` via the unified segmented-index creation path (`docs/internals/indexes-and-segments.md`).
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
        let snap = self.load_live_seg_snapshot(&self.inner.fts, "fulltext", index_name)?;
        Ok(FtsStats {
            doc_count: snap.doc_count(),
            vocab_size: snap.vocab_size(),
            memory_bytes: usize::try_from(snap.memory_bytes()).unwrap_or(usize::MAX),
        })
    }
}

type FtsExecOutput = (u64, Candidates, Vec<(RowId, f32)>, bool);

impl crate::Txn<'_> {
    fn own_fts_writes(
        &self,
        table: TableId,
        budget: &mut rizzdb_core::ReadBudget,
    ) -> Result<(Candidates, FxMap<u64, Option<Row>>)> {
        self.collect_own_overlay(table, budget, |op, b| {
            let row = match op {
                WriteOp::Insert(r) | WriteOp::Update(r, _) | WriteOp::Patch(r, ..) => {
                    Some(r.clone())
                }
                WriteOp::Delete(..) | WriteOp::Cancelled => None,
            };
            let entry_bytes = 32usize.saturating_add(
                row.as_ref()
                    .map_or(0, rizzdb_core::query_memory::row_entry_bytes),
            );
            b.grow(entry_bytes)?;
            Ok(row)
        })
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
        let snap = self.load_covered_seg_snapshot(
            &self.engine.fts,
            index,
            table,
            false,
            |s, ts| s.covers(ts),
            |s| {
                (s.lower <= s.upper).then_some(rizzdb_core::SnapshotInterval {
                    lower: s.lower,
                    upper: s.upper,
                })
            },
        )?;

        let mut own_budget = rizzdb_core::ReadBudget::new(self.statement());
        let (own_bm, own_map) = self.own_fts_writes(table, &mut own_budget)?;
        self.check_cancel()?;
        let stmt = self.statement();
        let mut bm_res = rizzdb_core::ctx::Reservation::new(stmt.get());
        let dirty = snap.dirty_after(read_ts);
        bm_res.grow(dirty.approx_bytes())?;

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
        bm_res.grow(affected.approx_bytes())?;
        let mut overlay_res = rizzdb_core::ctx::Reservation::new(stmt.get());
        let mut overlay = FtsDelta::empty();
        let mut scratch = FtsInsertScratch::default();
        let mut title = String::new();
        let mut body = String::new();
        let sync_overlay_res =
            |overlay: &FtsDelta, res: &mut rizzdb_core::ctx::Reservation<'_>| -> Result<()> {
                let want = usize::try_from(overlay.approx_bytes()).unwrap_or(usize::MAX);
                let held = res.bytes();
                if want > held {
                    res.grow(want - held)?;
                } else if held > want {
                    res.shrink(held - want);
                }
                Ok(())
            };

        for (i, (&doc_id, opt_row)) in own_map.iter().enumerate() {
            if (i & 0x3f) == 0 {
                self.check_cancel()?;
            }
            if let Some(row) = opt_row {
                let resolved = self.resolve_row_slots(row, columns)?;
                extract_title_body_into(&resolved, table_def, columns, &mut title, &mut body);
                let doc = PreparedFtsDoc::from_text(&title, &body, &mut scratch);
                overlay.insert_overlay_doc(doc_id, &doc);
                sync_overlay_res(&overlay, &mut overlay_res)?;
            }
        }

        let mut to_fetch = dirty;
        to_fetch.and_not_assign(&own_bm);
        bm_res.grow(to_fetch.approx_bytes())?;
        if !to_fetch.is_empty() {
            let (unique_cols, pos_to_col) = dedup_fts_columns(columns);
            self.for_each_recheck_batch(
                table,
                table_def,
                &unique_cols,
                &to_fetch,
                1_024,
                |batch| {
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
                        sync_overlay_res(&overlay, &mut overlay_res)?;
                    }
                    Ok(())
                },
            )?;
        }

        if need_matched {
            let res =
                snap.search_with_overlay(query, within, limit, &affected, &overlay, stmt.get())?;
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
        let parsed = rizzdb_core::ParsedObjectName::parse_sql_ident(index_name);
        let idx_id = self
            .resolve_index(&parsed, &["public".to_owned()])
            .ok_or_else(|| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("unknown fulltext index {index_name:?}"),
            })?;
        let (table, columns, _) = self.resolve_fts_index_by_id(idx_id)?;
        Ok((idx_id, table, columns))
    }

    /// Returns the exact set of live document `RowId`s matching `term` in fulltext index `idx_id`
    /// using a quoted single-term exact query (no prefix or typo fallback).
    pub(crate) fn fts_exact_term_matched_by_id(
        &self,
        idx_id: IndexId,
        term: &str,
    ) -> Result<Candidates> {
        let (table, columns, name) = self.resolve_fts_index_by_id(idx_id)?;
        let quoted = format!("\"{term}\"");
        self.guarded(Some(table), || {
            let table_def = self.table_def_unguarded(table)?;
            let (total_hits, matched, _, used_typo_fallback) = self.fts_exec_snapshot(
                idx_id, table, &table_def, &columns, &quoted, None, 1, true, false,
            )?;
            if used_typo_fallback {
                return Err(Error::storage_corrupted(
                    format!("index {name}"),
                    0,
                    format!("quoted exact FTS query {quoted:?} triggered typo fallback"),
                ));
            }
            if total_hits != matched.len() {
                return Err(Error::storage_corrupted(
                    format!("index {name}"),
                    0,
                    format!(
                        "exact FTS query {quoted:?} reported total_hits={total_hits} != matched.len()={}",
                        matched.len()
                    ),
                ));
            }
            Ok(matched)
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

            let stmt = self.statement();
            let mut fetch_budget = rizzdb_core::ReadBudget::new(stmt.clone());
            let (_, own_map) = self.own_fts_writes(table, &mut fetch_budget)?;
            let mut sorted_ids: Vec<RowId> = top_docs
                .iter()
                .filter_map(|&(id, _)| (!own_map.contains_key(&id.sequence)).then_some(id))
                .collect();
            sorted_ids.sort_unstable();
            sorted_ids.dedup();
            fetch_budget.grow(
                sorted_ids
                    .len()
                    .saturating_mul(std::mem::size_of::<RowId>()),
            )?;
            let mut by_id: FxMap<RowId, Row> = FxMap::new();
            if !sorted_ids.is_empty() {
                let conform = self.conformer(table)?;
                let reader = self.reader_of(table);
                let chunk_len = self.engine.work_batch().max(1);
                for part in sorted_ids.chunks(chunk_len) {
                    self.check_cancel()?;
                    let fetched = reader
                        .multi_get(
                            self.snapshot().read_ts,
                            part,
                            Projection::Rows,
                            crate::table::ReadCache::Fill,
                            Some(&stmt),
                        )?
                        .into_rows();
                    for (id, _ts, row) in fetched {
                        let conformed = conform.row(row);
                        fetch_budget.grow(32usize.saturating_add(
                            rizzdb_core::query_memory::row_entry_bytes(&conformed),
                        ))?;
                        by_id.insert(id, conformed);
                    }
                }
            }
            for (idx, (id, score)) in top_docs.into_iter().enumerate() {
                if (idx & 0x3f) == 0 {
                    self.check_cancel()?;
                }
                if let Some(opt_row) = own_map.get(&id.sequence) {
                    if let Some(row) = opt_row {
                        let resolved = self.resolve_row_budgeted(row.clone(), &mut fetch_budget)?;
                        hits.rows.push((score, resolved));
                        hits.ids.push(id);
                    }
                } else if let Some(row) = by_id.remove(&id) {
                    let resolved = self.resolve_row_blobs_budgeted(row, &mut fetch_budget)?;
                    hits.rows.push((score, resolved));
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
