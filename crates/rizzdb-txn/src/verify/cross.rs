//! Bounded cross-structure verification comparing live table rows against `.blb` references,
//! PK/secondary ordered indexes, and ready bitmap, JSON bitmap, and full-text indexes.

use rizzdb_core::{FxMap, FxSet};
use std::collections::BTreeMap;

use rizzdb_core::{
    ColumnId, Error, IndexDef, IndexKind, Key, KeyRange, MAX_JSON_FLATTEN_DEPTH, Row, RowId,
    TableDef, Value, json_flatten_scalars,
};
use rizzdb_index::fts::tokenize;
use rizzdb_log::Vfs;
use rizzdb_log::files::{FileId, FileKind, file_name};

use super::{
    VerifiedBlob, VerifyCtx, VerifyErrorClass, VerifyFinding, VerifyFindingKind, VerifyReport,
    classify_verify_err,
};
use crate::{EngineInner, FacetRequest, FacetSelect, JsonBitmapPred, Txn};

const MAX_SAMPLES: usize = 32;

type OrderedIndexInfo<'a> = (&'a IndexDef, rizzdb_index::ordered::OrderedIx);

struct TableCrossSamples {
    bitmap: Vec<BTreeMap<Value, usize>>,
    json_probe_sets: Vec<FxSet<(String, Value)>>,
    json_probes: Vec<Vec<(String, Value)>>,
    fts: Vec<BTreeMap<String, usize>>,
    fts_title_buf: String,
    fts_body_buf: String,
}

impl TableCrossSamples {
    fn new(bitmap_len: usize, json_len: usize, fts_len: usize) -> Self {
        Self {
            bitmap: vec![BTreeMap::new(); bitmap_len],
            json_probe_sets: vec![FxSet::new(); json_len],
            json_probes: vec![Vec::new(); json_len],
            fts: vec![BTreeMap::new(); fts_len],
            fts_title_buf: String::new(),
            fts_body_buf: String::new(),
        }
    }
}

impl EngineInner {
    pub(super) fn verify_cross_structures_with_vfs(
        &self,
        ro: &Txn,
        _blob_vfs: &dyn Vfs,
        verified_blobs: &FxMap<FileId, VerifiedBlob>,
        ctx: VerifyCtx<'_>,
        report: &mut VerifyReport,
    ) -> rizzdb_core::Result<()> {
        let read_ts = ro.snapshot.read_ts;
        let mut tables = ro.live_tables();
        tables.sort_by_key(|t| t.id);

        for table_def in &tables {
            ctx.check()?;
            report.tables_checked += 1;
            let mut indexes = ro.indexes_of(table_def.id);
            indexes.sort_by_key(|d| d.id);

            let ordered_ixs = collect_ordered_indexes(ro, table_def, &indexes);
            // Filter each derived index family by snapshot readiness/coverage so concurrent online
            // index builds do not produce false positives (`docs/internals/storage-and-wal.md`).
            let bitmap_ixs: Vec<&IndexDef> = indexes
                .iter()
                .filter(|ix| {
                    matches!(ix.kind, IndexKind::Bitmap { .. })
                        && self
                            .bitmap_segments
                            .get(ix.id)
                            .and_then(|live| live.load_snapshot())
                            .is_some_and(|snap| snap.lower <= read_ts)
                })
                .collect();
            let json_ixs: Vec<(&IndexDef, ColumnId)> = indexes
                .iter()
                .filter_map(|ix| match ix.kind {
                    IndexKind::JsonBitmap { column }
                        if self
                            .json_bitmaps
                            .get(ix.id)
                            .and_then(|live| live.load_snapshot())
                            .is_some_and(|snap| snap.covers(read_ts)) =>
                    {
                        Some((ix, column))
                    }
                    _ => None,
                })
                .collect();
            let fts_ixs: Vec<(&IndexDef, &[ColumnId])> = indexes
                .iter()
                .filter_map(|ix| match &ix.kind {
                    IndexKind::Fulltext { columns }
                        if self
                            .fts
                            .get(ix.id)
                            .and_then(|live| live.snapshot())
                            .is_some_and(|snap| snap.covers(read_ts)) =>
                    {
                        Some((ix, columns.as_slice()))
                    }
                    _ => None,
                })
                .collect();

            let mut samples =
                TableCrossSamples::new(bitmap_ixs.len(), json_ixs.len(), fts_ixs.len());
            let mut ordered_expected_counts = vec![0u64; ordered_ixs.len()];
            let mut table_row_count = 0u64;
            let mut skipped_rows = 0u64;
            let scan_res = ro.scan_chunks_raw(table_def.id, |chunk: Vec<(RowId, Row)>| {
                for (rid, raw_row) in chunk {
                    if table_row_count.is_multiple_of(64) {
                        ctx.check()?;
                    }
                    table_row_count += 1;
                    // Validate blob registration/bounds first, then read and CRC-verify each
                    // blob exactly once through the pooled `VfsBlobReader` inside `resolve_row`.
                    let raw_blob_failed =
                        verify_row_blob_bounds(table_def, rid, &raw_row, verified_blobs, report);
                    if raw_blob_failed {
                        skipped_rows += 1;
                        continue;
                    }
                    let row = match ro.resolve_row(raw_row) {
                        Ok(r) => r,
                        Err(e) => {
                            record_cross_err(
                                report,
                                e,
                                VerifyFindingKind::BlobCorrupted,
                                table_def.name.display_sql(),
                                format_args!("failed to resolve row {rid:?}"),
                            )?;
                            skipped_rows += 1;
                            continue;
                        }
                    };
                    if let Err(e) = table_def.check_row(&row) {
                        report.findings.push(VerifyFinding {
                            kind: VerifyFindingKind::FileCorrupted,
                            target: table_def.name.display_sql(),
                            detail: format!("row {:?} failed schema validation: {e}", rid),
                        });
                    }
                    verify_row_ordered_indexes(
                        ro,
                        table_def,
                        rid,
                        &row,
                        &ordered_ixs,
                        &mut ordered_expected_counts,
                        report,
                    )?;
                    sample_row_derived_indexes(
                        table_def,
                        &row,
                        &bitmap_ixs,
                        &json_ixs,
                        &fts_ixs,
                        &mut samples,
                    );
                }
                Ok(true)
            });

            if let Err(e) = scan_res {
                push_scan_error_finding(table_def, e, "table scan failed", report)?;
                continue;
            }

            ctx.check()?;
            verify_ordered_index_counts(
                ro,
                table_def,
                &ordered_ixs,
                &ordered_expected_counts,
                table_row_count,
                skipped_rows,
                ctx,
                report,
            )?;
            if skipped_rows == 0 {
                ctx.check()?;
                verify_bitmap_indexes(
                    ro,
                    table_def,
                    &bitmap_ixs,
                    &samples.bitmap,
                    table_row_count,
                    ctx,
                    report,
                )?;
            }
            ctx.check()?;
            verify_json_bitmap_indexes(
                ro,
                table_def,
                &json_ixs,
                &samples.json_probes,
                table_row_count,
                ctx,
                report,
            )?;
            if skipped_rows == 0 {
                ctx.check()?;
                verify_fts_indexes(ro, table_def, &fts_ixs, &samples.fts, ctx, report)?;
            }
        }
        Ok(())
    }
}

fn collect_ordered_indexes<'a>(
    ro: &Txn,
    table_def: &TableDef,
    indexes: &'a [IndexDef],
) -> Vec<OrderedIndexInfo<'a>> {
    indexes
        .iter()
        .filter_map(|ix| {
            if !ix.is_ordered() || !ro.index_readable(ix.id) {
                return None;
            }
            Some((ix, rizzdb_index::ordered::OrderedIx::new(ix, table_def)))
        })
        .collect()
}

/// Checks out-of-row `.blb` registration & bounds BEFORE resolving the row via pooled
/// `VfsBlobReader` (`docs/internals/storage-and-wal.md`, `ADR-0106`).
fn verify_row_blob_bounds(
    table_def: &TableDef,
    rid: RowId,
    raw_row: &Row,
    verified_blobs: &FxMap<FileId, VerifiedBlob>,
    report: &mut VerifyReport,
) -> bool {
    let mut raw_blob_failed = false;
    for &(_, _kind, bref) in raw_row.blobs() {
        let fid = FileId(bref.file_id);
        let bname = file_name(fid, FileKind::Blob);
        match verified_blobs.get(&fid) {
            None => {
                raw_blob_failed = true;
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::BlobMissing,
                    target: bname,
                    detail: format!(
                        "table {} row {:?} references unregistered blob file {}",
                        table_def.name, rid, bref.file_id
                    ),
                });
            }
            Some(VerifiedBlob::IoError) => {
                // File-level verification already recorded `VerifyFindingKind::IoError` for this
                // `.blb` file; skip row-level bounds/resolution to avoid fabricating `BlobMissing`.
                raw_blob_failed = true;
            }
            Some(VerifiedBlob::Ok(fref)) => {
                if bref.offset.saturating_add(u64::from(bref.len)) > fref.len {
                    raw_blob_failed = true;
                    report.findings.push(VerifyFinding {
                        kind: VerifyFindingKind::BlobCorrupted,
                        target: bname,
                        detail: format!(
                            "table {} row {:?} blob ref offset={} len={} exceeds file len {}",
                            table_def.name, rid, bref.offset, bref.len, fref.len
                        ),
                    });
                }
            }
        }
    }
    raw_blob_failed
}

/// Forward presence & uniqueness check for ordered indexes (`O(1)` RAM per row), counting how
/// many live rows satisfy each index's predicate for the pigeonhole count check (`docs/internals/indexes-and-segments.md`).
fn verify_row_ordered_indexes(
    ro: &Txn,
    table_def: &TableDef,
    rid: RowId,
    row: &Row,
    ordered_ixs: &[OrderedIndexInfo<'_>],
    expected_counts: &mut [u64],
    report: &mut VerifyReport,
) -> rizzdb_core::Result<()> {
    for (pos, (ix, oix)) in ordered_ixs.iter().enumerate() {
        let tuple = match oix.eval_tuple(table_def, row) {
            Ok(Some(t)) => t,
            Ok(None) => continue,
            Err(e) => {
                report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IndexMismatch,
                    target: format!("{}.{}", table_def.name, ix.name),
                    detail: format!("failed to evaluate index expression for row {:?}: {e}", rid),
                });
                continue;
            }
        };
        expected_counts[pos] += 1;
        let key_cols = oix.cols();
        match Key::encode_index(key_cols, &tuple, rid) {
            Ok(exact_key) => {
                let exact_range = KeyRange {
                    lower: std::ops::Bound::Included(exact_key.clone()),
                    upper: std::ops::Bound::Included(exact_key),
                };
                match ro.index_entries(ix.id, &exact_range, Some(2)) {
                    Ok(entries) => {
                        if entries.len() != 1 || entries[0].1 != rid || entries[0].0 != tuple {
                            report.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::IndexMismatch,
                                target: format!("{}.{}", table_def.name, ix.name),
                                detail: format!(
                                    "row {:?} missing or mismatched in ordered index (got {} entries)",
                                    rid,
                                    entries.len()
                                ),
                            });
                        }
                    }
                    Err(Error::NotCovered(_)) => continue,
                    Err(e) => record_cross_err(
                        report,
                        e,
                        VerifyFindingKind::IndexMismatch,
                        format!("{}.{}", table_def.name, ix.name),
                        "ordered index probe failed",
                    )?,
                }
            }
            Err(e) => report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::IndexMismatch,
                target: format!("{}.{}", table_def.name, ix.name),
                detail: format!("failed to encode index key for row {:?}: {e}", rid),
            }),
        }

        if oix.unique
            && tuple.iter().all(|v| !matches!(v, Value::Null))
            && let Ok(range) = KeyRange::index_prefix(key_cols, &tuple)
        {
            match ro.index_range_count(ix.id, &range) {
                Ok(cnt) if cnt != 1 => report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IndexMismatch,
                    target: format!("{}.{}", table_def.name, ix.name),
                    detail: format!("unique index count for row {:?} is {cnt}, expected 1", rid),
                }),
                Err(Error::NotCovered(_)) => continue,
                Err(e) => record_cross_err(
                    report,
                    e,
                    VerifyFindingKind::IndexMismatch,
                    format!("{}.{}", table_def.name, ix.name),
                    "unique index range count failed",
                )?,
                Ok(_) => {}
            }
        }
    }
    Ok(())
}

fn sample_row_derived_indexes(
    table_def: &TableDef,
    row: &Row,
    bitmap_ixs: &[&IndexDef],
    json_ixs: &[(&IndexDef, ColumnId)],
    fts_ixs: &[(&IndexDef, &[ColumnId])],
    samples: &mut TableCrossSamples,
) {
    // Bounded samples for bitmap indexes.
    for (bi, ix) in bitmap_ixs.iter().enumerate() {
        if let IndexKind::Bitmap { columns } = &ix.kind
            && let Some(first_col) = columns.first()
            && first_col.bands.is_none()
        {
            let val = row.slot(table_def, first_col.column);
            if !matches!(val, Value::Null) {
                if let Some(cnt) = samples.bitmap[bi].get_mut(val) {
                    *cnt += 1;
                } else if samples.bitmap[bi].len() < MAX_SAMPLES {
                    samples.bitmap[bi].insert(val.clone(), 1);
                }
            }
        }
    }

    // Bounded sample probe discovery for JSON bitmap indexes.
    for (ji, (_, col_id)) in json_ixs.iter().enumerate() {
        if samples.json_probes[ji].len() >= MAX_SAMPLES {
            continue;
        }
        if let Value::Json(j) = row.slot(table_def, *col_id)
            && let Ok(scalars) = json_flatten_scalars(j, MAX_JSON_FLATTEN_DEPTH)
        {
            for (path, sv) in scalars {
                if samples.json_probes[ji].len() >= MAX_SAMPLES {
                    break;
                }
                let key = (path, sv);
                if samples.json_probe_sets[ji].insert(key.clone()) {
                    samples.json_probes[ji].push(key);
                }
            }
        }
    }

    // Bounded samples for FTS indexes: extract both `Text` and `Json` columns with
    // `extract_title_body_into` and tokenize with `emit_parts = true` (`docs/internals/storage-and-wal.md`).
    for (fi, (_, cols)) in fts_ixs.iter().enumerate() {
        crate::fts::extract_title_body_into(
            row,
            table_def,
            cols,
            &mut samples.fts_title_buf,
            &mut samples.fts_body_buf,
        );
        let mut seen_terms: FxSet<String> = FxSet::new();
        for tok in tokenize(&samples.fts_title_buf, true)
            .into_iter()
            .chain(tokenize(&samples.fts_body_buf, true))
        {
            if seen_terms.insert(tok.clone()) {
                if tokenize(&tok, false).as_slice() != [tok.as_str()] {
                    continue;
                }
                if let Some(cnt) = samples.fts[fi].get_mut(&tok) {
                    *cnt += 1;
                } else if samples.fts[fi].len() < MAX_SAMPLES {
                    samples.fts[fi].insert(tok, 1);
                }
            }
        }
    }
}

/// Single-authority error classifier for Step-5 cross-structure verification (`VerifyErrorClass`):
/// - `Abort` (`QueryCancelled`, `MemoryBudgetExceeded`, `Closed`, `Poisoned`) propagates as `Err`.
/// - `Io` records `VerifyFindingKind::IoError` (never misclassified as data corruption/mismatch).
/// - `Corruption` records `corruption_kind` (`BlobCorrupted`, `FileCorrupted`, or `IndexMismatch`).
fn record_cross_err(
    report: &mut VerifyReport,
    err: Error,
    corruption_kind: VerifyFindingKind,
    target: String,
    context: impl std::fmt::Display,
) -> rizzdb_core::Result<()> {
    match classify_verify_err(err) {
        VerifyErrorClass::Abort(err) => Err(err),
        VerifyErrorClass::Io(err) => {
            report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::IoError,
                target,
                detail: format!("{context}: {err}"),
            });
            Ok(())
        }
        VerifyErrorClass::Corruption(err) => {
            report.findings.push(VerifyFinding {
                kind: corruption_kind,
                target,
                detail: format!("{context}: {err}"),
            });
            Ok(())
        }
    }
}

fn push_scan_error_finding(
    table_def: &TableDef,
    e: Error,
    context: &str,
    report: &mut VerifyReport,
) -> rizzdb_core::Result<()> {
    let corruption_kind = match &e {
        Error::CheckpointCorrupted(c) if c.file.ends_with(".blb") => {
            VerifyFindingKind::BlobCorrupted
        }
        Error::StorageCorrupted(c) if c.file.ends_with(".blb") => VerifyFindingKind::BlobCorrupted,
        _ => VerifyFindingKind::FileCorrupted,
    };
    record_cross_err(
        report,
        e,
        corruption_kind,
        table_def.name.display_sql(),
        context,
    )
}

/// Reverse count check for ordered indexes (pigeonhole: forward match + exact predicate-matching
/// count proves zero missing, zero excluded-row leaks, and zero dangling entries).
#[allow(clippy::too_many_arguments)]
fn verify_ordered_index_counts(
    ro: &Txn,
    table_def: &TableDef,
    ordered_ixs: &[OrderedIndexInfo<'_>],
    expected_counts: &[u64],
    table_row_count: u64,
    skipped_rows: u64,
    ctx: VerifyCtx<'_>,
    report: &mut VerifyReport,
) -> rizzdb_core::Result<()> {
    for (pos, (ix, oix)) in ordered_ixs.iter().enumerate() {
        ctx.check()?;
        if oix.is_partial() && skipped_rows > 0 {
            continue;
        }
        report.indexes_checked += 1;
        let expected = if oix.is_partial() {
            expected_counts[pos]
        } else {
            table_row_count
        };
        match ro.index_range_count(ix.id, &KeyRange::all()) {
            Ok(got) if got != expected => report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::IndexMismatch,
                target: format!("{}.{}", table_def.name, ix.name),
                detail: format!(
                    "ordered index entry count {got} != expected matching row count {expected}"
                ),
            }),
            Err(Error::NotCovered(_)) => continue,
            Err(e) => record_cross_err(
                report,
                e,
                VerifyFindingKind::IndexMismatch,
                format!("{}.{}", table_def.name, ix.name),
                "ordered index count failed",
            )?,
            Ok(_) => {}
        }
    }
    Ok(())
}

fn verify_bitmap_indexes(
    ro: &Txn,
    table_def: &TableDef,
    bitmap_ixs: &[&IndexDef],
    bitmap_samples: &[BTreeMap<Value, usize>],
    table_row_count: u64,
    ctx: VerifyCtx<'_>,
    report: &mut VerifyReport,
) -> rizzdb_core::Result<()> {
    for (bi, ix) in bitmap_ixs.iter().enumerate() {
        ctx.check()?;
        report.indexes_checked += 1;
        let IndexKind::Bitmap { columns } = &ix.kind else {
            continue;
        };
        if columns.is_empty() {
            continue;
        }
        // Check total live row count in bounded memory without enumerating every distinct value
        // via `clean_value_counts`: capture the snapshot directly and reconcile any post-`read_ts`
        // dirty rows in 1,024-row chunks.
        let snap = match ro.bitmap_capture(ix, true) {
            Ok(s) => s,
            Err(Error::NotCovered(_)) => continue,
            Err(e) => {
                record_cross_err(
                    report,
                    e,
                    VerifyFindingKind::IndexMismatch,
                    format!("{}.{}", table_def.name, ix.name),
                    "bitmap snapshot capture failed",
                )?;
                continue;
            }
        };
        let mut bm_budget = rizzdb_core::ReadBudget::new(ro.statement());
        let dirty = snap.dirty_after(0, ro.snapshot.read_ts);
        bm_budget.grow(dirty.approx_bytes())?;
        let live_upper = snap.live_rows_at_upper();
        bm_budget.grow(live_upper.approx_bytes())?;
        let live_count = if dirty.is_empty() {
            live_upper.len()
        } else {
            let mut clean_live = live_upper.clone();
            bm_budget.grow(clean_live.approx_bytes())?;
            clean_live.and_not_assign(&dirty);
            let mut total = clean_live.len();
            let reader = ro.reader_of(table_def.id);
            let mut chunk = Vec::with_capacity(1_024.min(dirty.len() as usize));
            let mut iter = dirty.iter();
            let mut dirty_err = None;
            loop {
                ctx.check()?;
                chunk.clear();
                for seq in iter.by_ref().take(1_024) {
                    chunk.push(RowId::new(seq));
                }
                if chunk.is_empty() {
                    break;
                }
                match reader.multi_get(
                    ro.snapshot.read_ts,
                    &chunk,
                    crate::table::Projection::Columns {
                        def: table_def,
                        columns: &[],
                    },
                    crate::table::ReadCache::NoFill,
                    None,
                ) {
                    Ok(crate::table::Fetched::Columns(batch)) => {
                        total += batch.row_ids.len() as u64;
                    }
                    Ok(crate::table::Fetched::Rows(rows)) => {
                        total += rows.len() as u64;
                    }
                    Err(e) => {
                        dirty_err = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = dirty_err {
                record_cross_err(
                    report,
                    e,
                    VerifyFindingKind::IndexMismatch,
                    format!("{}.{}", table_def.name, ix.name),
                    "bitmap dirty-row reconciliation failed",
                )?;
                continue;
            }
            total
        };
        if live_count != table_row_count {
            report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::IndexMismatch,
                target: format!("{}.{}", table_def.name, ix.name),
                detail: format!(
                    "bitmap index matched {live_count} != table row count {table_row_count}"
                ),
            });
        }
        // Probe only the bounded sample set (<= 32 distinct values) with `counts: Vec::new()`,
        // keeping memory O(sample_hits) instead of O(all distinct values).
        for (sample_val, want_cnt) in &bitmap_samples[bi] {
            ctx.check()?;
            let req = FacetRequest {
                table: table_def.id,
                rows: None,
                rows_not: None,
                filters: vec![FacetSelect::new(ix.id, 0, vec![sample_val.clone()])],
                selections: Vec::new(),
                counts: Vec::new(),
            };
            match ro.facet_counts_filtered(&req) {
                Ok(fc) if fc.matched != *want_cnt => report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IndexMismatch,
                    target: format!("{}.{}", table_def.name, ix.name),
                    detail: format!(
                        "bitmap count for {sample_val:?} is {}, expected {want_cnt}",
                        fc.matched
                    ),
                }),
                Err(Error::NotCovered(_)) => break,
                Err(e) => record_cross_err(
                    report,
                    e,
                    VerifyFindingKind::IndexMismatch,
                    format!("{}.{}", table_def.name, ix.name),
                    "bitmap sample check failed",
                )?,
                Ok(_) => {}
            }
        }
    }
    Ok(())
}

fn verify_json_bitmap_indexes(
    ro: &Txn,
    table_def: &TableDef,
    json_ixs: &[(&IndexDef, ColumnId)],
    json_probes: &[Vec<(String, Value)>],
    table_row_count: u64,
    ctx: VerifyCtx<'_>,
    report: &mut VerifyReport,
) -> rizzdb_core::Result<()> {
    // Compute exact expected counts for sampled JSON bitmap probes in one bounded projected
    // column pass (`docs/internals/storage-and-wal.md`).
    let mut json_expected: Vec<Vec<u64>> = json_probes
        .iter()
        .map(|probes| vec![0u64; probes.len()])
        .collect();
    let active_json_ixs: Vec<usize> = json_probes
        .iter()
        .enumerate()
        .filter_map(|(ji, probes)| (!probes.is_empty()).then_some(ji))
        .collect();
    let mut json_eval_scan_ok = true;
    if !active_json_ixs.is_empty() {
        let mut proj_cols: Vec<ColumnId> = Vec::new();
        let mut ix_proj_pos: Vec<(usize, usize)> = Vec::with_capacity(active_json_ixs.len());
        for ji in active_json_ixs {
            let col = json_ixs[ji].1;
            let pos = match proj_cols.iter().position(|&c| c == col) {
                Some(p) => p,
                None => {
                    let p = proj_cols.len();
                    proj_cols.push(col);
                    p
                }
            };
            ix_proj_pos.push((ji, pos));
        }
        if let Err(e) = ro.scan_projected_chunks(table_def.id, &proj_cols, |batch| {
            ctx.check()?;
            for row_i in 0..batch.row_ids.len() {
                if (row_i & 0x3f) == 0 {
                    ctx.check()?;
                }
                for &(ji, col_pos) in &ix_proj_pos {
                    let val = batch.columns[col_pos].get(row_i);
                    for (pi, (path, sv)) in json_probes[ji].iter().enumerate() {
                        if crate::json_bitmap::match_json_values_row(
                            &val,
                            path,
                            std::slice::from_ref(sv),
                        ) {
                            json_expected[ji][pi] += 1;
                        }
                    }
                }
            }
            Ok(true)
        }) {
            json_eval_scan_ok = false;
            push_scan_error_finding(
                table_def,
                e,
                "JSON bitmap verification projection scan failed",
                report,
            )?;
        }
    }

    for (ji, (ix, _)) in json_ixs.iter().enumerate() {
        ctx.check()?;
        report.indexes_checked += 1;
        match ro.json_bitmap_eval(ix.id, &[]) {
            Ok(all_cands) => {
                if all_cands.len() != table_row_count {
                    report.findings.push(VerifyFinding {
                        kind: VerifyFindingKind::IndexMismatch,
                        target: format!("{}.{}", table_def.name, ix.name),
                        detail: format!(
                            "JSON bitmap live doc count {} != table row count {table_row_count}",
                            all_cands.len()
                        ),
                    });
                }
            }
            Err(Error::NotCovered(_)) => continue,
            Err(e) => record_cross_err(
                report,
                e,
                VerifyFindingKind::IndexMismatch,
                format!("{}.{}", table_def.name, ix.name),
                "JSON bitmap eval failed",
            )?,
        }
        if json_eval_scan_ok {
            for (pi, (path, sv)) in json_probes[ji].iter().enumerate() {
                ctx.check()?;
                let want_cnt = json_expected[ji][pi];
                let pred = [JsonBitmapPred::Values {
                    path: path.as_str(),
                    values: std::slice::from_ref(sv),
                }];
                match ro.json_bitmap_eval(ix.id, &pred) {
                    Ok(cands) if cands.len() != want_cnt => report.findings.push(VerifyFinding {
                        kind: VerifyFindingKind::IndexMismatch,
                        target: format!("{}.{}", table_def.name, ix.name),
                        detail: format!(
                            "JSON bitmap count for {path}={sv:?} is {}, expected {want_cnt}",
                            cands.len()
                        ),
                    }),
                    Err(Error::NotCovered(_)) => break,
                    Err(e) => record_cross_err(
                        report,
                        e,
                        VerifyFindingKind::IndexMismatch,
                        format!("{}.{}", table_def.name, ix.name),
                        "JSON bitmap sample eval failed",
                    )?,
                    Ok(_) => {}
                }
            }
        }
    }
    Ok(())
}

fn verify_fts_indexes(
    ro: &Txn,
    table_def: &TableDef,
    fts_ixs: &[(&IndexDef, &[ColumnId])],
    fts_samples: &[BTreeMap<String, usize>],
    ctx: VerifyCtx<'_>,
    report: &mut VerifyReport,
) -> rizzdb_core::Result<()> {
    for (fi, (ix, _)) in fts_ixs.iter().enumerate() {
        ctx.check()?;
        report.indexes_checked += 1;
        for (term, want_cnt) in &fts_samples[fi] {
            ctx.check()?;
            match ro.fts_exact_term_count_by_id(ix.id, term) {
                Ok(got_cnt) if got_cnt != *want_cnt as u64 => report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IndexMismatch,
                    target: format!("{}.{}", table_def.name, ix.name),
                    detail: format!(
                        "FTS hit count for term {term:?} is {got_cnt}, expected {want_cnt}"
                    ),
                }),
                Err(Error::NotCovered(_)) => break,
                Err(e) => record_cross_err(
                    report,
                    e,
                    VerifyFindingKind::IndexMismatch,
                    format!("{}.{}", table_def.name, ix.name),
                    "FTS search failed",
                )?,
                Ok(_) => {}
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::verify::VerifyCtx;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use rizzdb_core::{ColumnDef, ColumnId, DataType, Error, Row, TableDefInput, Value};
    use rizzdb_log::{SimVfs, Vfs};

    use crate::{Engine, EngineConfig, Maintenance, VerifyOptions};

    #[test]
    fn verify_cross_structures_cancels_and_resolves_out_of_row_blobs_via_pool() {
        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0));
        let cfg = EngineConfig {
            maintenance: Maintenance::Manual,
            ..EngineConfig::default()
        };
        let engine = Engine::create(vfs, cfg).expect("create engine");
        let (tbl, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("blobs"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "payload".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .expect("create table");
        // Insert rows with large text values so out-of-row `.blb` storage is exercised.
        let large_text = "b".repeat(80 * 1024);
        let mut tx = engine.begin();
        for i in 0..8i64 {
            tx.insert(
                tbl,
                Row::new(vec![Value::Int64(i), Value::text(&large_text)]),
            )
            .expect("insert");
        }
        tx.commit().expect("commit").expect("committed");
        engine.checkpoint_flushing().expect("checkpoint");

        // Normal full verify must succeed with zero findings across out-of-row blobs.
        let report = engine.verify(VerifyOptions::default()).expect("verify");
        assert!(
            report.findings.is_empty(),
            "expected zero verify findings, got {:?}",
            report.findings
        );
        assert_eq!(report.tables_checked, 1);

        // Pre-set cancellation flag directly inside cross-structure verification.
        let ro = engine.begin_read_only();
        let cancel = AtomicBool::new(true);
        let mut report2 = crate::VerifyReport::default();
        let err = engine
            .inner
            .verify_cross_structures_with_vfs(
                &ro,
                engine.inner.vfs.as_ref(),
                &rizzdb_core::FxMap::new(),
                VerifyCtx::online(Some(&cancel), None, &engine.inner.close),
                &mut report2,
            )
            .expect_err("cross-structure verify must honour cancellation");
        assert!(matches!(err, Error::QueryCancelled { .. }));
        drop(ro);
        engine.close().expect("close");
    }

    #[test]
    fn verify_high_cardinality_bitmap_cancel_and_fts_overlay_budget() {
        use rizzdb_core::ctx::{Resources, SharedResources};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TightRes {
            budget: usize,
            used: AtomicUsize,
        }
        impl Resources for TightRes {
            fn check_cancel(&self) -> rizzdb_core::Result<()> {
                Ok(())
            }
            fn reserve(&self, bytes: usize) -> rizzdb_core::Result<()> {
                let next = self.used.fetch_add(bytes, Ordering::Relaxed) + bytes;
                if next > self.budget {
                    self.used.fetch_sub(bytes, Ordering::Relaxed);
                    return Err(Error::MemoryBudgetExceeded {
                        used: next,
                        budget: self.budget,
                    });
                }
                Ok(())
            }
            fn release(&self, bytes: usize) {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
            }
            fn statement_micros(&self) -> i64 {
                0
            }
            fn time_zone(&self) -> &rizzdb_core::TimeZone {
                &rizzdb_core::TimeZone::UTC
            }
            fn is_read_only(&self) -> bool {
                false
            }
            fn enum_def(
                &self,
                _id: rizzdb_core::EnumTypeId,
            ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
                None
            }
            fn random_u64(&self) -> u64 {
                rizzdb_core::ctx::default_random_u64()
            }
            fn hash_seed(&self) -> (u64, u64) {
                (0, 0)
            }
        }

        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0));
        let cfg = EngineConfig {
            maintenance: Maintenance::Manual,
            ..EngineConfig::default()
        };
        let engine = Engine::create(vfs, cfg).expect("create engine");
        let (tbl, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("docs"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "cat".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "body".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .expect("create table");
        engine
            .create_bitmap_index(
                "ix_bm",
                tbl,
                &[rizzdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: None,
                }],
            )
            .expect("create bitmap");
        engine
            .create_fulltext_index("ix_fts", tbl, vec![ColumnId::new(2)])
            .expect("create fts");

        let mut tx = engine.begin();
        for i in 0..120i64 {
            let unique_words: String = (0..25).map(|w| format!("w{i}_{w} ")).collect();
            tx.insert(
                tbl,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("cat_{i:04}")),
                    Value::text(&format!("alpha {unique_words}")),
                ]),
            )
            .expect("insert");
        }
        tx.commit().expect("commit").expect("committed");
        engine.checkpoint_flushing().expect("checkpoint");

        // 1. Bounded-sample bitmap verification succeeds with zero findings, and `verify_cancellable_arc`
        // propagates `QueryCancelled`.
        let report = engine
            .verify_cancellable_arc(VerifyOptions::default(), None)
            .expect("verify ok");
        assert!(
            report.findings.is_empty(),
            "findings: {:?}",
            report.findings
        );
        assert!(report.indexes_checked >= 2);
        let cancelled = Arc::new(AtomicBool::new(true));
        let err = engine
            .verify_cancellable_arc(VerifyOptions::default(), Some(cancelled))
            .expect_err("cancelled verify must fail");
        assert!(matches!(err, Error::QueryCancelled { .. }));

        // 2. Pin a snapshot, update existing FTS rows post-snapshot, and verify `fts_exec_snapshot`
        // meters its historical `FtsDelta` overlay against statement `Resources`.
        let pinned = engine.begin_read_only();
        let mut wtx = engine.begin();
        for i in 0..120u64 {
            wtx.update(
                tbl,
                rizzdb_core::RowId::new(i),
                Row::new(vec![
                    Value::Int64(i as i64),
                    Value::text(&format!("cat_{i:04}")),
                    Value::text("updated_body"),
                ]),
            )
            .expect("update dirty");
        }
        wtx.commit().expect("commit").expect("committed");

        let tight = Arc::new(TightRes {
            budget: 4 * 1024,
            used: AtomicUsize::new(0),
        });
        let _guard = pinned.enter_statement(SharedResources::new(tight.clone()));
        let err = pinned
            .fts_rank("ix_fts", "alpha", None, 10)
            .expect_err("FtsDelta overlay exceeding budget must fail");
        assert!(
            matches!(err, Error::MemoryBudgetExceeded { .. }),
            "expected MemoryBudgetExceeded, got {err:?}"
        );
        assert_eq!(tight.used.load(Ordering::Relaxed), 0);
        drop(_guard);
        drop(pinned);
        engine.close().expect("close");
    }

    #[test]
    fn verify_cross_structures_propagates_memory_budget_exceeded() {
        use rizzdb_core::ctx::{Resources, SharedResources};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TinyRes {
            budget: usize,
            used: AtomicUsize,
        }
        impl Resources for TinyRes {
            fn check_cancel(&self) -> rizzdb_core::Result<()> {
                Ok(())
            }
            fn reserve(&self, bytes: usize) -> rizzdb_core::Result<()> {
                let next = self.used.fetch_add(bytes, Ordering::Relaxed) + bytes;
                if next > self.budget {
                    self.used.fetch_sub(bytes, Ordering::Relaxed);
                    return Err(Error::MemoryBudgetExceeded {
                        used: next,
                        budget: self.budget,
                    });
                }
                Ok(())
            }
            fn release(&self, bytes: usize) {
                self.used.fetch_sub(bytes, Ordering::Relaxed);
            }
            fn statement_micros(&self) -> i64 {
                0
            }
            fn time_zone(&self) -> &rizzdb_core::TimeZone {
                &rizzdb_core::TimeZone::UTC
            }
            fn is_read_only(&self) -> bool {
                false
            }
            fn enum_def(
                &self,
                _id: rizzdb_core::EnumTypeId,
            ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
                None
            }
            fn random_u64(&self) -> u64 {
                rizzdb_core::ctx::default_random_u64()
            }
            fn hash_seed(&self) -> (u64, u64) {
                (0, 0)
            }
        }

        let vfs: Arc<dyn Vfs> = Arc::new(SimVfs::new(0x55));
        let cfg = EngineConfig {
            maintenance: Maintenance::Manual,
            ..EngineConfig::default()
        };
        let engine = Engine::create(vfs, cfg).expect("create engine");
        let (tbl, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("items"),
                columns: vec![
                    ColumnDef {
                        name: "id".to_owned(),
                        data_type: DataType::Int64,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "cat".to_owned(),
                        data_type: DataType::Text,
                        nullable: false,
                    },
                    ColumnDef {
                        name: "doc".to_owned(),
                        data_type: DataType::Json,
                        nullable: false,
                    },
                ],
                primary_key: vec![ColumnId::ZERO],
            })
            .expect("create table");
        engine
            .create_ordered_index("ix_cat", tbl, vec![ColumnId::new(1)], false)
            .expect("create ordered");
        engine
            .create_bitmap_index(
                "ix_bm",
                tbl,
                &[rizzdb_core::BitmapColumn {
                    column: ColumnId::new(1),
                    bands: None,
                }],
            )
            .expect("create bitmap");
        engine
            .create_json_bitmap_index("ix_jbm", tbl, ColumnId::new(2))
            .expect("create json bitmap");

        let mut tx = engine.begin();
        for i in 0..64i64 {
            let j = rizzdb_core::Json::parse(&format!(r#"{{"tag":"t{}"}}"#, i % 8)).expect("json");
            tx.insert(
                tbl,
                Row::new(vec![
                    Value::Int64(i),
                    Value::text(&format!("cat_{}", i % 8)),
                    Value::Json(j),
                ]),
            )
            .expect("insert");
        }
        tx.commit().expect("commit").expect("committed");
        engine.checkpoint_flushing().expect("checkpoint");

        let ro = engine.begin_read_only();
        let tiny = Arc::new(TinyRes {
            budget: 32,
            used: AtomicUsize::new(0),
        });
        let _guard = ro.enter_statement(SharedResources::new(tiny.clone()));
        let mut report = crate::VerifyReport::default();
        let err = engine
            .inner
            .verify_cross_structures_with_vfs(
                &ro,
                engine.inner.vfs.as_ref(),
                &rizzdb_core::FxMap::new(),
                VerifyCtx::offline(),
                &mut report,
            )
            .expect_err("tiny budget must abort cross-verification with MemoryBudgetExceeded");
        assert!(
            matches!(err, Error::MemoryBudgetExceeded { .. }),
            "expected MemoryBudgetExceeded, got {err:?}"
        );
        assert!(
            report.findings.is_empty(),
            "resource exhaustion must not record false corruption findings: {:?}",
            report.findings
        );
        assert_eq!(tiny.used.load(Ordering::Relaxed), 0);
        drop(_guard);
        drop(ro);
        engine.close().expect("close");
    }

    #[test]
    fn record_cross_err_and_scan_finding_respect_verify_error_class() {
        use super::{push_scan_error_finding, record_cross_err};
        use crate::{VerifyFindingKind, VerifyReport};

        let vfs = Arc::new(SimVfs::new(0xC055));
        let engine = Engine::create(vfs, EngineConfig::default()).expect("engine");
        let (t, _) = engine
            .create_table(TableDefInput {
                name: rizzdb_core::ObjectName::in_public("t"),
                columns: vec![ColumnDef {
                    name: "id".to_owned(),
                    data_type: DataType::Int64,
                    nullable: false,
                }],
                primary_key: vec![ColumnId::ZERO],
            })
            .expect("table");
        let ro = engine.begin_read_only();
        let table_def = ro
            .live_tables()
            .into_iter()
            .find(|td| td.id == t)
            .expect("table_def");
        drop(ro);

        // 1. Transient Error::Io must record IoError, NEVER BlobCorrupted / FileCorrupted / IndexMismatch.
        let mut rep = VerifyReport::default();
        record_cross_err(
            &mut rep,
            Error::io(
                "read",
                "seg.seg".to_owned(),
                "simulated transient io".to_owned(),
            ),
            VerifyFindingKind::IndexMismatch,
            "t.ix".to_owned(),
            "probe",
        )
        .expect("Io must not abort");
        assert_eq!(rep.findings.len(), 1);
        assert_eq!(rep.findings[0].kind, VerifyFindingKind::IoError);

        // 2. StorageCorrupted on projection scan must record FileCorrupted, NEVER IoError.
        let mut rep_corrupt = VerifyReport::default();
        push_scan_error_finding(
            &table_def,
            Error::storage_corrupted("000001.run".to_owned(), 0, "bad crc".to_owned()),
            "JSON bitmap verification projection scan failed",
            &mut rep_corrupt,
        )
        .expect("Corruption must record finding");
        assert_eq!(rep_corrupt.findings.len(), 1);
        assert_eq!(
            rep_corrupt.findings[0].kind,
            VerifyFindingKind::FileCorrupted
        );

        // 3. Blob corruption records BlobCorrupted; Abort errors always propagate as Err.
        let mut rep_blob = VerifyReport::default();
        push_scan_error_finding(
            &table_def,
            Error::checkpoint_corrupted("000007.blb".to_owned(), "blob crc".to_owned()),
            "table scan failed",
            &mut rep_blob,
        )
        .expect("Blob corruption records finding");
        assert_eq!(rep_blob.findings[0].kind, VerifyFindingKind::BlobCorrupted);
        engine.close().expect("close");

        let mut rep_abort = VerifyReport::default();
        let err = record_cross_err(
            &mut rep_abort,
            Error::MemoryBudgetExceeded {
                used: 64,
                budget: 32,
            },
            VerifyFindingKind::IndexMismatch,
            "t.ix".to_owned(),
            "probe",
        )
        .expect_err("MemoryBudgetExceeded must abort");
        assert!(matches!(err, Error::MemoryBudgetExceeded { .. }));
        assert!(rep_abort.findings.is_empty());

        let err_old = record_cross_err(
            &mut rep_abort,
            Error::SnapshotTooOld {
                requested: rizzdb_core::Timestamp::new(1),
                horizon: rizzdb_core::Timestamp::new(10),
            },
            VerifyFindingKind::IndexMismatch,
            "t.ix".to_owned(),
            "probe",
        )
        .expect_err("SnapshotTooOld must abort");
        assert!(matches!(err_old, Error::SnapshotTooOld { .. }));
        assert!(rep_abort.findings.is_empty());

        let err_scan_old = push_scan_error_finding(
            &table_def,
            Error::SnapshotTooOld {
                requested: rizzdb_core::Timestamp::new(1),
                horizon: rizzdb_core::Timestamp::new(10),
            },
            "table scan failed",
            &mut rep_abort,
        )
        .expect_err("SnapshotTooOld on scan must abort");
        assert!(matches!(err_scan_old, Error::SnapshotTooOld { .. }));
        assert!(rep_abort.findings.is_empty());
    }
}
