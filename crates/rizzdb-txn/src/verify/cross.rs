//! Bounded cross-structure verification comparing live table rows against `.blb` references,
//! PK/secondary ordered indexes, and ready bitmap, JSON bitmap, and full-text indexes.

use rizzdb_core::{FxMap, FxSet};
use std::collections::BTreeMap;

use rizzdb_core::{
    BitmapColumn, ColumnId, Error, IndexDef, IndexKind, Key, KeyRange, MAX_JSON_FLATTEN_DEPTH,
    ReadBudget, Row, RowId, TableDef, Value, json_flatten_scalars,
};
use rizzdb_index::fts::tokenize;
use rizzdb_index::pbitmap::Candidates;
use rizzdb_log::Vfs;
use rizzdb_log::files::{FileId, FileKind, file_name};

use super::{
    VerifiedBlob, VerifyCtx, VerifyErrorClass, VerifyFinding, VerifyFindingKind, VerifyReport,
    classify_verify_err,
};
use crate::{EngineInner, FacetRequest, FacetSelect, JsonBitmapPred, Txn};

const MAX_SAMPLES: usize = 32;

type OrderedIndexInfo<'a> = (&'a IndexDef, rizzdb_index::ordered::OrderedIx);
type BitmapIndexInfo<'a> = (&'a IndexDef, &'a [BitmapColumn]);

#[derive(Default)]
struct BoundedCandidates {
    bm: Candidates,
    billed: usize,
}

impl BoundedCandidates {
    #[inline]
    fn insert(&mut self, seq: u64) {
        self.bm.insert(seq);
    }

    fn sync_budget(&mut self, budget: &mut ReadBudget) -> rizzdb_core::Result<()> {
        self.bm.run_optimize();
        let now = self.bm.approx_bytes();
        if now > self.billed {
            budget.grow(now - self.billed)?;
            self.billed = now;
        } else if now < self.billed {
            budget.shrink(self.billed - now);
            self.billed = now;
        }
        Ok(())
    }
}

struct TableCrossSamples {
    /// Exact expected `RowId` sets per `(bitmap_index, position, value_or_band_code)`.
    bitmap: Vec<Vec<BTreeMap<Value, BoundedCandidates>>>,
    json_probe_sets: Vec<FxSet<(String, Value)>>,
    json_probes: Vec<Vec<(String, Value)>>,
    /// Exact expected `RowId` sets per `(fts_index, term)`.
    fts: Vec<BTreeMap<String, BoundedCandidates>>,
    fts_title_buf: String,
    fts_body_buf: String,
}

impl TableCrossSamples {
    fn new(bitmap_ixs: &[BitmapIndexInfo<'_>], json_len: usize, fts_len: usize) -> Self {
        let bitmap = bitmap_ixs
            .iter()
            .map(|(_, cols)| (0..cols.len()).map(|_| BTreeMap::new()).collect())
            .collect();
        Self {
            bitmap,
            json_probe_sets: vec![FxSet::new(); json_len],
            json_probes: vec![Vec::new(); json_len],
            fts: (0..fts_len).map(|_| BTreeMap::new()).collect(),
            fts_title_buf: String::new(),
            fts_body_buf: String::new(),
        }
    }

    fn sync_budgets(&mut self, budget: &mut ReadBudget) -> rizzdb_core::Result<()> {
        for ix_positions in &mut self.bitmap {
            for pos_map in ix_positions {
                for bc in pos_map.values_mut() {
                    bc.sync_budget(budget)?;
                }
            }
        }
        for fts_map in &mut self.fts {
            for bc in fts_map.values_mut() {
                bc.sync_budget(budget)?;
            }
        }
        Ok(())
    }
}

fn check_candidates_eq(
    got: &Candidates,
    want: &Candidates,
    target: &str,
    label: &str,
    report: &mut VerifyReport,
) {
    if got == want {
        return;
    }
    let missing = want.and_not(got);
    let extra = got.and_not(want);
    let sample_missing = missing.iter().next();
    let sample_extra = extra.iter().next();
    report.findings.push(VerifyFinding {
        kind: VerifyFindingKind::IndexMismatch,
        target: target.to_owned(),
        detail: format!(
            "{label}: RowId set mismatch (got {} rows, expected {}; missing={} e.g. {:?}, extra={} e.g. {:?})",
            got.len(),
            want.len(),
            missing.len(),
            sample_missing,
            extra.len(),
            sample_extra,
        ),
    });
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

            // Compile-time exhaustive dispatch over every `IndexKind` variant (no `_ =>`),
            // filtering each family by snapshot readiness/coverage so concurrent online index
            // builds do not produce false positives (`docs/internals/storage-and-wal.md`).
            let mut ordered_ixs: Vec<OrderedIndexInfo<'_>> = Vec::new();
            let mut bitmap_ixs: Vec<BitmapIndexInfo<'_>> = Vec::new();
            let mut json_ixs: Vec<(&IndexDef, ColumnId)> = Vec::new();
            let mut fts_ixs: Vec<(&IndexDef, &[ColumnId])> = Vec::new();
            for ix in &indexes {
                match &ix.kind {
                    IndexKind::Ordered { .. } => {
                        if ro.index_readable(ix.id) {
                            ordered_ixs
                                .push((ix, rizzdb_index::ordered::OrderedIx::new(ix, table_def)));
                        }
                    }
                    IndexKind::Bitmap { columns } => {
                        if self
                            .bitmap_segments
                            .get(ix.id)
                            .and_then(|live| live.load_snapshot())
                            .is_some_and(|snap| snap.lower <= read_ts)
                        {
                            bitmap_ixs.push((ix, columns.as_slice()));
                        }
                    }
                    IndexKind::JsonBitmap { column } => {
                        if self
                            .json_bitmaps
                            .get(ix.id)
                            .and_then(|live| live.load_snapshot())
                            .is_some_and(|snap| snap.covers(read_ts))
                        {
                            json_ixs.push((ix, *column));
                        }
                    }
                    IndexKind::Fulltext { columns } => {
                        if self
                            .fts
                            .get(ix.id)
                            .and_then(|live| live.snapshot())
                            .is_some_and(|snap| snap.covers(read_ts))
                        {
                            fts_ixs.push((ix, columns.as_slice()));
                        }
                    }
                }
            }

            let mut samples = TableCrossSamples::new(&bitmap_ixs, json_ixs.len(), fts_ixs.len());
            let mut sample_budget = ReadBudget::new(ro.statement());
            let mut table_live_rids = BoundedCandidates::default();
            let mut ordered_expected_counts = vec![0u64; ordered_ixs.len()];
            let mut table_row_count = 0u64;
            let mut skipped_rows = 0u64;
            let scan_res = ro.scan_chunks_raw(table_def.id, |chunk: Vec<(RowId, Row)>| {
                for (rid, raw_row) in chunk {
                    if table_row_count.is_multiple_of(64) {
                        ctx.check()?;
                    }
                    table_row_count += 1;
                    table_live_rids.insert(rid.sequence);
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
                        rid,
                        &row,
                        &bitmap_ixs,
                        &json_ixs,
                        &fts_ixs,
                        &mut samples,
                    );
                }
                table_live_rids.sync_budget(&mut sample_budget)?;
                samples.sync_budgets(&mut sample_budget)?;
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
                    &table_live_rids.bm,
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
                &table_live_rids.bm,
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
    rid: RowId,
    row: &Row,
    bitmap_ixs: &[BitmapIndexInfo<'_>],
    json_ixs: &[(&IndexDef, ColumnId)],
    fts_ixs: &[(&IndexDef, &[ColumnId])],
    samples: &mut TableCrossSamples,
) {
    // Exact `RowId` sets for ALL bitmap positions (`pos >= 0`, both unbanded and `BANDS`).
    for (bi, (_, columns)) in bitmap_ixs.iter().enumerate() {
        for (pos, col) in columns.iter().enumerate() {
            let raw_val = row.slot(table_def, col.column);
            if col.bands.is_some() {
                let code = col.code_of(raw_val);
                samples.bitmap[bi][pos]
                    .entry(code)
                    .or_default()
                    .insert(rid.sequence);
            } else if !matches!(raw_val, Value::Null) {
                if let Some(bc) = samples.bitmap[bi][pos].get_mut(raw_val) {
                    bc.insert(rid.sequence);
                } else if samples.bitmap[bi][pos].len() < MAX_SAMPLES {
                    let mut bc = BoundedCandidates::default();
                    bc.insert(rid.sequence);
                    samples.bitmap[bi][pos].insert(raw_val.clone(), bc);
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

    // Bounded exact `RowId`-set samples for FTS indexes: extract both `Text` and `Json` columns
    // with `extract_title_body_into` and tokenize with `emit_parts = true`
    // (`docs/internals/storage-and-wal.md`).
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
                if let Some(bc) = samples.fts[fi].get_mut(&tok) {
                    bc.insert(rid.sequence);
                } else if samples.fts[fi].len() < MAX_SAMPLES {
                    let mut bc = BoundedCandidates::default();
                    bc.insert(rid.sequence);
                    samples.fts[fi].insert(tok, bc);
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
    bitmap_ixs: &[BitmapIndexInfo<'_>],
    bitmap_samples: &[Vec<BTreeMap<Value, BoundedCandidates>>],
    table_live_rids: &Candidates,
    ctx: VerifyCtx<'_>,
    report: &mut VerifyReport,
) -> rizzdb_core::Result<()> {
    let empty_cands = Candidates::new();
    for (bi, (ix, columns)) in bitmap_ixs.iter().enumerate() {
        ctx.check()?;
        report.indexes_checked += 1;
        if columns.is_empty() {
            continue;
        }
        let target = format!("{}.{}", table_def.name, ix.name);
        // Reconcile the exact live `RowId` set across ALL positions' post-`read_ts` dirty rows
        // in 1,024-row chunks and verify exact `RowId`-set equality against `table_live_rids`.
        let snap = match ro.bitmap_capture(ix, true) {
            Ok(s) => s,
            Err(Error::NotCovered(_)) => continue,
            Err(e) => {
                record_cross_err(
                    report,
                    e,
                    VerifyFindingKind::IndexMismatch,
                    target,
                    "bitmap snapshot capture failed",
                )?;
                continue;
            }
        };
        let mut bm_budget = ReadBudget::new(ro.statement());
        let mut dirty = Candidates::new();
        for pos in 0..columns.len() {
            dirty.or_assign(&snap.dirty_after(pos, ro.snapshot.read_ts));
        }
        dirty.run_optimize();
        bm_budget.grow(dirty.approx_bytes())?;
        let live_upper = snap.live_rows_at_upper();
        bm_budget.grow(live_upper.approx_bytes())?;
        let live_rids = if dirty.is_empty() {
            live_upper
        } else {
            let mut clean_live = live_upper;
            clean_live.and_not_assign(&dirty);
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
                        for rid in &batch.row_ids {
                            clean_live.insert(rid.sequence);
                        }
                    }
                    Ok(crate::table::Fetched::Rows(rows)) => {
                        for (rid, _, _) in &rows {
                            clean_live.insert(rid.sequence);
                        }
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
                    target,
                    "bitmap dirty-row reconciliation failed",
                )?;
                continue;
            }
            clean_live
        };
        check_candidates_eq(
            &live_rids,
            table_live_rids,
            &target,
            "bitmap live rows",
            report,
        );

        // Verify exact `RowId`-set membership for ALL positions (`pos >= 0`):
        // - `BANDS` positions: every band `0..=bounds.len()`, asserting per-band exact equality,
        //   pairwise disjointness, and partition union == `table_live_rids`.
        // - Unbanded positions: every sampled distinct value (`<= MAX_SAMPLES`).
        for (pos, col) in columns.iter().enumerate() {
            ctx.check()?;
            let Ok(pos_u8) = u8::try_from(pos) else {
                continue;
            };
            if let Some(bands) = &col.bands {
                let mut band_union = Candidates::new();
                let mut covered = true;
                for band_id in 0..=bands.bounds().len() as i64 {
                    ctx.check()?;
                    let band_val = Value::Int64(band_id);
                    let want = bitmap_samples[bi][pos]
                        .get(&band_val)
                        .map_or(&empty_cands, |bc| &bc.bm);
                    let req = FacetRequest {
                        table: table_def.id,
                        rows: None,
                        rows_not: None,
                        filters: vec![FacetSelect::new(ix.id, pos_u8, vec![band_val])],
                        selections: Vec::new(),
                        counts: Vec::new(),
                    };
                    match ro.try_facet_matched_rows(&req) {
                        Ok(Some(got)) => {
                            check_candidates_eq(
                                &got,
                                want,
                                &target,
                                &format!("bitmap BANDS pos={pos} band={band_id}"),
                                report,
                            );
                            if band_union.and_len_candidates(&got) != 0 {
                                report.findings.push(VerifyFinding {
                                    kind: VerifyFindingKind::IndexMismatch,
                                    target: target.clone(),
                                    detail: format!(
                                        "bitmap BANDS pos={pos} band={band_id} overlaps earlier bands"
                                    ),
                                });
                            }
                            band_union.or_assign(&got);
                        }
                        Ok(None) => {
                            covered = false;
                            break;
                        }
                        Err(Error::NotCovered(_)) => {
                            covered = false;
                            break;
                        }
                        Err(e) => {
                            covered = false;
                            record_cross_err(
                                report,
                                e,
                                VerifyFindingKind::IndexMismatch,
                                target.clone(),
                                format_args!("bitmap BANDS pos={pos} band={band_id} check failed"),
                            )?;
                            break;
                        }
                    }
                }
                if covered {
                    check_candidates_eq(
                        &band_union,
                        table_live_rids,
                        &target,
                        &format!("bitmap BANDS pos={pos} partition union"),
                        report,
                    );
                }
            } else {
                for (sample_val, want_bc) in &bitmap_samples[bi][pos] {
                    ctx.check()?;
                    let req = FacetRequest {
                        table: table_def.id,
                        rows: None,
                        rows_not: None,
                        filters: vec![FacetSelect::new(ix.id, pos_u8, vec![sample_val.clone()])],
                        selections: Vec::new(),
                        counts: Vec::new(),
                    };
                    match ro.try_facet_matched_rows(&req) {
                        Ok(Some(got)) => check_candidates_eq(
                            &got,
                            &want_bc.bm,
                            &target,
                            &format!("bitmap pos={pos} key={sample_val:?}"),
                            report,
                        ),
                        Ok(None) | Err(Error::NotCovered(_)) => break,
                        Err(e) => record_cross_err(
                            report,
                            e,
                            VerifyFindingKind::IndexMismatch,
                            target.clone(),
                            format_args!("bitmap pos={pos} sample check failed"),
                        )?,
                    }
                }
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
    table_live_rids: &Candidates,
    ctx: VerifyCtx<'_>,
    report: &mut VerifyReport,
) -> rizzdb_core::Result<()> {
    // Compute exact expected `RowId` sets for sampled JSON bitmap probes in one bounded projected
    // column pass (`docs/internals/storage-and-wal.md`).
    let mut json_budget = ReadBudget::new(ro.statement());
    let mut json_expected: Vec<Vec<BoundedCandidates>> = json_probes
        .iter()
        .map(|probes| {
            (0..probes.len())
                .map(|_| BoundedCandidates::default())
                .collect()
        })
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
                let seq = batch.row_ids[row_i].sequence;
                for &(ji, col_pos) in &ix_proj_pos {
                    let val = batch.columns[col_pos].get(row_i);
                    for (pi, (path, sv)) in json_probes[ji].iter().enumerate() {
                        if crate::json_bitmap::match_json_values_row(
                            &val,
                            path,
                            std::slice::from_ref(sv),
                        ) {
                            json_expected[ji][pi].insert(seq);
                        }
                    }
                }
            }
            for &(ji, _) in &ix_proj_pos {
                for bc in &mut json_expected[ji] {
                    bc.sync_budget(&mut json_budget)?;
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
        let target = format!("{}.{}", table_def.name, ix.name);
        match ro.json_bitmap_eval(ix.id, &[]) {
            Ok(all_cands) => check_candidates_eq(
                &all_cands,
                table_live_rids,
                &target,
                "JSON bitmap live rows",
                report,
            ),
            Err(Error::NotCovered(_)) => continue,
            Err(e) => record_cross_err(
                report,
                e,
                VerifyFindingKind::IndexMismatch,
                target.clone(),
                "JSON bitmap eval failed",
            )?,
        }
        if json_eval_scan_ok {
            for (pi, (path, sv)) in json_probes[ji].iter().enumerate() {
                ctx.check()?;
                let want = &json_expected[ji][pi].bm;
                let pred = [JsonBitmapPred::Values {
                    path: path.as_str(),
                    values: std::slice::from_ref(sv),
                }];
                match ro.json_bitmap_eval(ix.id, &pred) {
                    Ok(cands) => check_candidates_eq(
                        &cands,
                        want,
                        &target,
                        &format!("JSON bitmap probe {path}={sv:?}"),
                        report,
                    ),
                    Err(Error::NotCovered(_)) => break,
                    Err(e) => record_cross_err(
                        report,
                        e,
                        VerifyFindingKind::IndexMismatch,
                        target.clone(),
                        "JSON bitmap sample eval failed",
                    )?,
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
    fts_samples: &[BTreeMap<String, BoundedCandidates>],
    ctx: VerifyCtx<'_>,
    report: &mut VerifyReport,
) -> rizzdb_core::Result<()> {
    for (fi, (ix, _)) in fts_ixs.iter().enumerate() {
        ctx.check()?;
        report.indexes_checked += 1;
        let target = format!("{}.{}", table_def.name, ix.name);
        for (term, want_bc) in &fts_samples[fi] {
            ctx.check()?;
            match ro.fts_exact_term_matched_by_id(ix.id, term) {
                Ok(got) => check_candidates_eq(
                    &got,
                    &want_bc.bm,
                    &target,
                    &format!("FTS term {term:?}"),
                    report,
                ),
                Err(Error::NotCovered(_)) => break,
                Err(e) => record_cross_err(
                    report,
                    e,
                    VerifyFindingKind::IndexMismatch,
                    target.clone(),
                    "FTS search failed",
                )?,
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
                VerifyCtx::online(Some(&cancel), &engine.inner.close),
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
