//! Bounded cross-structure verification comparing live table rows against `.blb` references,
//! PK/secondary ordered indexes, and ready bitmap, JSON bitmap, and full-text indexes.

use std::collections::{BTreeMap, HashMap, HashSet};

use rizzdb_core::{
    ColumnId, Error, IndexColumn as KeyIndexColumn, IndexDef, IndexKind, Key, KeyRange,
    MAX_JSON_FLATTEN_DEPTH, Row, RowId, TableDef, Value, json_flatten_scalars,
};
use rizzdb_index::fts::tokenize;
use rizzdb_log::Vfs;
use rizzdb_log::files::{FileId, FileKind, FileRef, file_name};

use super::{VerifyFinding, VerifyFindingKind, VerifyReport};
use crate::{EngineInner, FacetRequest, IndexColumn, JsonBitmapPred, Txn};

const MAX_SAMPLES: usize = 32;

type OrderedIndexInfo<'a> = (&'a IndexDef, Vec<KeyIndexColumn>, bool);

struct TableCrossSamples {
    bitmap: Vec<BTreeMap<Value, usize>>,
    json_probe_sets: Vec<HashSet<(String, Value)>>,
    json_probes: Vec<Vec<(String, Value)>>,
    fts: Vec<BTreeMap<String, usize>>,
    fts_title_buf: String,
    fts_body_buf: String,
}

impl TableCrossSamples {
    fn new(bitmap_len: usize, json_len: usize, fts_len: usize) -> Self {
        Self {
            bitmap: vec![BTreeMap::new(); bitmap_len],
            json_probe_sets: vec![HashSet::new(); json_len],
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
        verified_blobs: &HashMap<FileId, FileRef>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        report: &mut VerifyReport,
    ) -> rizzdb_core::Result<()> {
        let check_cancel = || -> rizzdb_core::Result<()> {
            if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                return Err(Error::QueryCancelled {
                    reason: "VERIFY cancelled".to_owned(),
                });
            }
            Ok(())
        };
        let read_ts = ro.snapshot.read_ts;
        let mut tables = ro.live_tables();
        tables.sort_by_key(|t| t.id);

        for table_def in &tables {
            check_cancel()?;
            report.tables_checked += 1;
            let mut indexes = ro.indexes_of(table_def.id);
            indexes.sort_by_key(|d| d.id);

            let ordered_ixs = collect_ordered_indexes(ro, table_def, &indexes);
            // Filter each derived index family by snapshot readiness/coverage so concurrent online
            // index builds do not produce false positives (`ADR-0101`).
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
            let mut table_row_count = 0u64;
            let scan_res = ro.scan_chunks_raw(table_def.id, |chunk: Vec<(RowId, Row)>| {
                for (rid, raw_row) in chunk {
                    if table_row_count.is_multiple_of(64) {
                        check_cancel()?;
                    }
                    table_row_count += 1;
                    // Validate blob registration/bounds first, then read and CRC-verify each
                    // blob exactly once through the pooled `VfsBlobReader` inside `resolve_row`.
                    let raw_blob_failed =
                        verify_row_blob_bounds(table_def, rid, &raw_row, verified_blobs, report);
                    if raw_blob_failed {
                        continue;
                    }
                    let row = match ro.resolve_row(raw_row) {
                        Ok(r) => r,
                        Err(e) => {
                            report.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::BlobCorrupted,
                                target: table_def.name.clone(),
                                detail: format!("failed to resolve row {:?}: {e}", rid),
                            });
                            continue;
                        }
                    };
                    if let Err(e) = table_def.check_row(&row) {
                        report.findings.push(VerifyFinding {
                            kind: VerifyFindingKind::FileCorrupted,
                            target: table_def.name.clone(),
                            detail: format!("row {:?} failed schema validation: {e}", rid),
                        });
                    }
                    verify_row_ordered_indexes(ro, table_def, rid, &row, &ordered_ixs, report);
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
                if matches!(e, Error::QueryCancelled { .. }) {
                    return Err(e);
                }
                push_scan_error_finding(table_def, &e, report);
                continue;
            }

            check_cancel()?;
            verify_ordered_index_counts(ro, table_def, &ordered_ixs, table_row_count, report);
            check_cancel()?;
            verify_bitmap_indexes(
                ro,
                table_def,
                &bitmap_ixs,
                &samples.bitmap,
                table_row_count,
                report,
            );
            check_cancel()?;
            verify_json_bitmap_indexes(
                ro,
                table_def,
                &json_ixs,
                &samples.json_probes,
                table_row_count,
                report,
            );
            check_cancel()?;
            verify_fts_indexes(ro, table_def, &fts_ixs, &samples.fts, report);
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
            let IndexKind::Ordered {
                columns,
                unique,
                desc,
            } = &ix.kind
            else {
                return None;
            };
            if !ro.index_readable(ix.id) {
                return None;
            }
            let key_cols: Vec<KeyIndexColumn> = columns
                .iter()
                .enumerate()
                .map(|(pos, cid)| {
                    let cdef = &table_def.columns[cid.index()];
                    KeyIndexColumn {
                        data_type: cdef.data_type,
                        nullable: cdef.nullable,
                        desc: desc.get(pos).copied().unwrap_or(false),
                    }
                })
                .collect();
            Some((ix, key_cols, *unique))
        })
        .collect()
}

/// Checks out-of-row `.blb` registration & bounds BEFORE resolving the row via pooled
/// `VfsBlobReader` (`ADR-0101`, `ADR-0106`).
fn verify_row_blob_bounds(
    table_def: &TableDef,
    rid: RowId,
    raw_row: &Row,
    verified_blobs: &HashMap<FileId, FileRef>,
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
            Some(fref) => {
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

/// Forward presence & uniqueness check for ordered indexes (`O(1)` RAM per row).
fn verify_row_ordered_indexes(
    ro: &Txn,
    table_def: &TableDef,
    rid: RowId,
    row: &Row,
    ordered_ixs: &[OrderedIndexInfo<'_>],
    report: &mut VerifyReport,
) {
    for (ix, key_cols, unique) in ordered_ixs {
        let IndexKind::Ordered { columns, .. } = &ix.kind else {
            continue;
        };
        let tuple: Vec<Value> = columns
            .iter()
            .map(|c| row.slot(table_def, *c).clone())
            .collect();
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
                    Err(e) => report.findings.push(VerifyFinding {
                        kind: VerifyFindingKind::IndexMismatch,
                        target: format!("{}.{}", table_def.name, ix.name),
                        detail: format!("ordered index probe failed: {e}"),
                    }),
                }
            }
            Err(e) => report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::IndexMismatch,
                target: format!("{}.{}", table_def.name, ix.name),
                detail: format!("failed to encode index key for row {:?}: {e}", rid),
            }),
        }

        if *unique
            && tuple.iter().all(|v| !matches!(v, Value::Null))
            && let (Ok(lo), Ok(hi)) = (
                Key::encode_index(key_cols, &tuple, RowId::new(0)),
                Key::encode_index(key_cols, &tuple, RowId::new(u64::MAX)),
            )
        {
            let range = KeyRange {
                lower: std::ops::Bound::Included(lo),
                upper: std::ops::Bound::Included(hi),
            };
            match ro.index_range_count(ix.id, &range) {
                Ok(cnt) if cnt != 1 => report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IndexMismatch,
                    target: format!("{}.{}", table_def.name, ix.name),
                    detail: format!("unique index count for row {:?} is {cnt}, expected 1", rid),
                }),
                Err(e) => report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IndexMismatch,
                    target: format!("{}.{}", table_def.name, ix.name),
                    detail: format!("unique index range count failed: {e}"),
                }),
                Ok(_) => {}
            }
        }
    }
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
    // `extract_title_body_into` and tokenize with `emit_parts = true` (`ADR-0101`).
    for (fi, (_, cols)) in fts_ixs.iter().enumerate() {
        crate::fts::extract_title_body_into(
            row,
            table_def,
            cols,
            &mut samples.fts_title_buf,
            &mut samples.fts_body_buf,
        );
        let mut seen_terms: HashSet<String> = HashSet::new();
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

fn push_scan_error_finding(table_def: &TableDef, e: &Error, report: &mut VerifyReport) {
    let kind = match e {
        Error::CheckpointCorrupted { file, .. } if file.ends_with(".blb") => {
            VerifyFindingKind::BlobCorrupted
        }
        Error::StorageCorrupted { .. } | Error::CheckpointCorrupted { .. } => {
            VerifyFindingKind::FileCorrupted
        }
        _ => VerifyFindingKind::IoError,
    };
    report.findings.push(VerifyFinding {
        kind,
        target: table_def.name.clone(),
        detail: format!("table scan failed: {e}"),
    });
}

/// Reverse count check for ordered indexes (pigeonhole: forward match + exact count proves
/// zero missing and zero dangling entries).
fn verify_ordered_index_counts(
    ro: &Txn,
    table_def: &TableDef,
    ordered_ixs: &[OrderedIndexInfo<'_>],
    table_row_count: u64,
    report: &mut VerifyReport,
) {
    for (ix, _, _) in ordered_ixs {
        report.indexes_checked += 1;
        match ro.index_range_count(ix.id, &KeyRange::all()) {
            Ok(got) if got != table_row_count => report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::IndexMismatch,
                target: format!("{}.{}", table_def.name, ix.name),
                detail: format!(
                    "ordered index entry count {got} != table row count {table_row_count}"
                ),
            }),
            Err(e) => report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::IndexMismatch,
                target: format!("{}.{}", table_def.name, ix.name),
                detail: format!("ordered index count failed: {e}"),
            }),
            Ok(_) => {}
        }
    }
}

fn verify_bitmap_indexes(
    ro: &Txn,
    table_def: &TableDef,
    bitmap_ixs: &[&IndexDef],
    bitmap_samples: &[BTreeMap<Value, usize>],
    table_row_count: u64,
    report: &mut VerifyReport,
) {
    for (bi, ix) in bitmap_ixs.iter().enumerate() {
        report.indexes_checked += 1;
        let IndexKind::Bitmap { columns } = &ix.kind else {
            continue;
        };
        if columns.is_empty() {
            continue;
        }
        let req = FacetRequest {
            table: table_def.id,
            rows: None,
            rows_not: None,
            filters: Vec::new(),
            selections: Vec::new(),
            counts: vec![IndexColumn {
                index: ix.id,
                position: 0,
            }],
        };
        match ro.facet_counts_filtered(&req) {
            Ok(fc) => {
                if fc.matched as u64 != table_row_count {
                    report.findings.push(VerifyFinding {
                        kind: VerifyFindingKind::IndexMismatch,
                        target: format!("{}.{}", table_def.name, ix.name),
                        detail: format!(
                            "bitmap index matched {} != table row count {table_row_count}",
                            fc.matched
                        ),
                    });
                }
                if let Some(col_counts) = fc.columns.first() {
                    let map: BTreeMap<&Value, usize> =
                        col_counts.iter().map(|(v, n)| (v, *n)).collect();
                    for (sample_val, want_cnt) in &bitmap_samples[bi] {
                        let got_cnt = map.get(sample_val).copied().unwrap_or(0);
                        if got_cnt != *want_cnt {
                            report.findings.push(VerifyFinding {
                                kind: VerifyFindingKind::IndexMismatch,
                                target: format!("{}.{}", table_def.name, ix.name),
                                detail: format!(
                                    "bitmap count for {sample_val:?} is {got_cnt}, expected {want_cnt}"
                                ),
                            });
                        }
                    }
                }
            }
            Err(Error::NotCovered { .. }) => {}
            Err(e) => report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::IndexMismatch,
                target: format!("{}.{}", table_def.name, ix.name),
                detail: format!("bitmap facet check failed: {e}"),
            }),
        }
    }
}

fn verify_json_bitmap_indexes(
    ro: &Txn,
    table_def: &TableDef,
    json_ixs: &[(&IndexDef, ColumnId)],
    json_probes: &[Vec<(String, Value)>],
    table_row_count: u64,
    report: &mut VerifyReport,
) {
    // Compute exact expected counts for sampled JSON bitmap probes in one bounded projected
    // column pass (`ADR-0101`).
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
            for row_i in 0..batch.row_ids.len() {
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
            report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::IoError,
                target: table_def.name.clone(),
                detail: format!("JSON bitmap verification projection scan failed: {e}"),
            });
        }
    }

    for (ji, (ix, _)) in json_ixs.iter().enumerate() {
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
            Err(Error::NotCovered { .. }) => continue,
            Err(e) => report.findings.push(VerifyFinding {
                kind: VerifyFindingKind::IndexMismatch,
                target: format!("{}.{}", table_def.name, ix.name),
                detail: format!("JSON bitmap eval failed: {e}"),
            }),
        }
        if json_eval_scan_ok {
            for (pi, (path, sv)) in json_probes[ji].iter().enumerate() {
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
                    Err(Error::NotCovered { .. }) => break,
                    Err(e) => report.findings.push(VerifyFinding {
                        kind: VerifyFindingKind::IndexMismatch,
                        target: format!("{}.{}", table_def.name, ix.name),
                        detail: format!("JSON bitmap sample eval failed: {e}"),
                    }),
                    Ok(_) => {}
                }
            }
        }
    }
}

fn verify_fts_indexes(
    ro: &Txn,
    table_def: &TableDef,
    fts_ixs: &[(&IndexDef, &[ColumnId])],
    fts_samples: &[BTreeMap<String, usize>],
    report: &mut VerifyReport,
) {
    for (fi, (ix, _)) in fts_ixs.iter().enumerate() {
        report.indexes_checked += 1;
        for (term, want_cnt) in &fts_samples[fi] {
            match ro.fts_exact_term_count_by_id(ix.id, term) {
                Ok(got_cnt) if got_cnt != *want_cnt as u64 => report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IndexMismatch,
                    target: format!("{}.{}", table_def.name, ix.name),
                    detail: format!(
                        "FTS hit count for term {term:?} is {got_cnt}, expected {want_cnt}"
                    ),
                }),
                Err(Error::NotCovered { .. }) => break,
                Err(e) => report.findings.push(VerifyFinding {
                    kind: VerifyFindingKind::IndexMismatch,
                    target: format!("{}.{}", table_def.name, ix.name),
                    detail: format!("FTS search failed: {e}"),
                }),
                Ok(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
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
                name: "blobs".to_owned(),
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
                &std::collections::HashMap::new(),
                Some(&cancel),
                &mut report2,
            )
            .expect_err("cross-structure verify must honour cancellation");
        assert!(matches!(err, Error::QueryCancelled { .. }));
        drop(ro);
        engine.close().expect("close");
    }
}
