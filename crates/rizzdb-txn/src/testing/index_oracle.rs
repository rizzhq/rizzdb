//! Index-versus-scan oracle (`ADR-0083`, `ADR-0008`, `ADR-0046`, `ADR-0049`).
//!
//! Compares every live ordered, bitmap/facet, JSON path bitmap, and full-text index against a
//! full table scan at the exact same MVCC snapshot (including dirty rows and uncommitted writes).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::time::Duration;

use rizzdb_core::ctx::Unmetered;
use rizzdb_core::{
    ColumnId, DataType, IndexColumn as KeyIndexColumn, IndexDef, IndexKind, Key, KeyRange,
    MAX_JSON_FLATTEN_DEPTH, Row, RowId, TableDef, Value, ValueRange, coerce_shredded_scalar,
    json_extract_scalar, json_extract_typed, json_flatten_scalars,
};
use rizzdb_index::fts::{FtsIndex, tokenize};
use rizzdb_index::pbitmap::Candidates;

use crate::{EngineInner, FacetRequest, FacetSelect, IndexColumn, JsonBitmapPred, Txn};

/// Counts of indexes and queries verified by the index-versus-scan oracle.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct IndexOracleStats {
    /// Live tables with at least one index checked.
    pub tables_checked: usize,
    /// Readable ordered indexes checked against a full table scan.
    pub ordered_checked: usize,
    /// Bitmap / facet indexes checked against a full table scan.
    pub bitmap_checked: usize,
    /// JSON path bitmap indexes checked against a full table scan.
    pub json_bitmap_checked: usize,
    /// Full-text indexes checked against a full table scan.
    pub fulltext_checked: usize,
    /// Individual index queries compared against full-scan evaluation.
    pub queries_checked: usize,
}

impl IndexOracleStats {
    /// Accumulates counts from another oracle run.
    pub fn add(&mut self, other: &Self) {
        self.tables_checked += other.tables_checked;
        self.ordered_checked += other.ordered_checked;
        self.bitmap_checked += other.bitmap_checked;
        self.json_bitmap_checked += other.json_bitmap_checked;
        self.fulltext_checked += other.fulltext_checked;
        self.queries_checked += other.queries_checked;
    }
}

/// Small deterministic PRNG (SplitMix64) so the oracle needs no `rand` dependency in `rizzdb-txn`.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn gen_usize(&mut self, upper: usize) -> usize {
        if upper <= 1 {
            return 0;
        }
        usize::try_from(self.next_u64() % (upper as u64)).unwrap_or(0)
    }
}

/// Waits for all live bitmap indexes to cover `engine.visible_ts()` and checks every live index
/// across every table against a full table scan at one fresh read-only snapshot.
///
/// # Panics
///
/// On any index-versus-scan mismatch, missing bitmap attachment within 60 s, or unexpected read
/// error.
pub fn check_engine_indexes_vs_scan(engine: &EngineInner, seed: u64) -> IndexOracleStats {
    let ts = engine.visible_ts();
    let wait = Duration::from_secs(60);
    let bitmap_ids: Vec<_> = {
        let ro = engine.begin_read_only();
        ro.live_tables()
            .into_iter()
            .flat_map(|t| ro.indexes_of(t.id))
            .filter(|d| matches!(d.kind, IndexKind::Bitmap { .. }))
            .map(|d| d.id)
            .collect()
    };
    for id in bitmap_ids {
        assert!(
            engine.wait_for_index(id, ts, wait),
            "bitmap index {id:?} did not cover visible_ts {ts}"
        );
    }
    let tx = engine.begin_read_only();
    check_txn_indexes_vs_scan(&tx, seed)
}

/// Checks every live ordered, bitmap, JSON path, and full-text index visible at `tx`'s snapshot
/// (including dirty rows and `tx`'s own uncommitted writes) against a full table scan at the same
/// snapshot.
///
/// # Panics
///
/// On any discrepancy between an index query and full-scan evaluation.
pub fn check_txn_indexes_vs_scan(tx: &Txn<'_>, seed: u64) -> IndexOracleStats {
    let mut stats = IndexOracleStats::default();
    let mut rng = Rng::new(seed);
    let mut tables = tx.live_tables();
    tables.sort_by_key(|t| t.id);

    for table_def in &tables {
        let mut indexes = tx.indexes_of(table_def.id);
        if indexes.is_empty() {
            continue;
        }
        indexes.sort_by_key(|d| d.id);
        let rows = tx
            .scan(table_def.id)
            .unwrap_or_else(|e| panic!("oracle scan table {:?}: {e:?}", table_def.name));
        stats.tables_checked += 1;

        for idx in &indexes {
            match &idx.kind {
                IndexKind::Ordered { .. } => {
                    if !tx.index_readable(idx.id) {
                        continue;
                    }
                    stats.queries_checked += check_ordered(tx, table_def, idx, &rows, &mut rng);
                    stats.ordered_checked += 1;
                }
                IndexKind::Bitmap { .. } => {
                    stats.queries_checked += check_bitmap(tx, table_def, idx, &rows, &mut rng);
                    stats.bitmap_checked += 1;
                }
                IndexKind::JsonBitmap { column } => {
                    stats.queries_checked +=
                        check_json_bitmap(tx, table_def, idx, *column, &rows, &mut rng);
                    stats.json_bitmap_checked += 1;
                }
                IndexKind::Fulltext { columns } => {
                    stats.queries_checked += check_fulltext(tx, idx, columns, &rows, &mut rng);
                    stats.fulltext_checked += 1;
                }
            }
        }
    }
    stats
}

fn check_ordered(
    tx: &Txn<'_>,
    table_def: &TableDef,
    idx: &IndexDef,
    rows: &[(RowId, Row)],
    rng: &mut Rng,
) -> usize {
    let IndexKind::Ordered {
        columns,
        unique,
        desc,
    } = &idx.kind
    else {
        return 0;
    };
    let mut queries = 0usize;
    let key_cols: Vec<KeyIndexColumn> = columns
        .iter()
        .enumerate()
        .map(|(pos, col_id)| {
            let cdef = &table_def.columns[col_id.index()];
            KeyIndexColumn {
                data_type: cdef.data_type,
                nullable: cdef.nullable,
                desc: desc.get(pos).copied().unwrap_or(false),
            }
        })
        .collect();

    let mut expected: Vec<(Key, Vec<Value>, RowId)> = rows
        .iter()
        .map(|(rid, row)| {
            let tuple: Vec<Value> = columns
                .iter()
                .map(|c| row.slot(table_def, *c).clone())
                .collect();
            let key = Key::encode_index(&key_cols, &tuple, *rid)
                .unwrap_or_else(|e| panic!("encode_index {:?}: {e:?}", idx.name));
            (key, tuple, *rid)
        })
        .collect();
    expected.sort_by(|a, b| a.0.cmp(&b.0));

    // 1. Full ordered entries in exact key order.
    let want_all: Vec<(Vec<Value>, RowId)> = expected
        .iter()
        .map(|(_, tuple, rid)| (tuple.clone(), *rid))
        .collect();
    let got_all = tx
        .index_entries(idx.id, &KeyRange::all(), None)
        .unwrap_or_else(|e| panic!("ordered index_entries all {:?}: {e:?}", idx.name));
    assert_eq!(
        got_all, want_all,
        "ordered index {:?} full entries mismatch",
        idx.name
    );
    queries += 1;

    // 2. Full count.
    let got_count = tx
        .index_range_count(idx.id, &KeyRange::all())
        .unwrap_or_else(|e| panic!("ordered index_range_count all {:?}: {e:?}", idx.name));
    assert_eq!(
        got_count,
        u64::try_from(expected.len()).unwrap_or(u64::MAX),
        "ordered index {:?} count mismatch",
        idx.name
    );
    queries += 1;

    // 3. First and last extreme tuples.
    let got_first = tx
        .index_extreme(idx.id, &KeyRange::all(), false)
        .unwrap_or_else(|e| panic!("ordered index_extreme first {:?}: {e:?}", idx.name));
    assert_eq!(
        got_first,
        expected.first().map(|(_, t, _)| t.clone()),
        "ordered index {:?} first extreme mismatch",
        idx.name
    );
    let got_last = tx
        .index_extreme(idx.id, &KeyRange::all(), true)
        .unwrap_or_else(|e| panic!("ordered index_extreme last {:?}: {e:?}", idx.name));
    assert_eq!(
        got_last,
        expected.last().map(|(_, t, _)| t.clone()),
        "ordered index {:?} last extreme mismatch",
        idx.name
    );
    queries += 2;

    // 4. Uniqueness invariant on non-NULL tuples.
    if *unique {
        let non_null: Vec<&Vec<Value>> = expected
            .iter()
            .filter(|(_, t, _)| !t.iter().any(|v| matches!(v, Value::Null)))
            .map(|(_, t, _)| t)
            .collect();
        for w in non_null.windows(2) {
            assert_ne!(
                w[0], w[1],
                "unique ordered index {:?} contains duplicate tuple {:?}",
                idx.name, w[0]
            );
        }
    }

    // 5. Prefix seek, bounded range seek, and LIMIT on non-NULL first-column values.
    let non_null_c0: Vec<Value> = expected
        .iter()
        .filter(|(_, t, _)| !matches!(t[0], Value::Null))
        .map(|(_, t, _)| t[0].clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !non_null_c0.is_empty() {
        let pick = non_null_c0[rng.gen_usize(non_null_c0.len())].clone();
        let prefix = KeyRange::index_prefix(&key_cols, std::slice::from_ref(&pick))
            .unwrap_or_else(|e| panic!("index_prefix {:?}: {e:?}", idx.name));
        let want_prefix: Vec<(Vec<Value>, RowId)> = expected
            .iter()
            .filter(|(k, _, _)| prefix.contains(k))
            .map(|(_, t, r)| (t.clone(), *r))
            .collect();
        let got_prefix = tx
            .index_entries(idx.id, &prefix, None)
            .unwrap_or_else(|e| panic!("ordered prefix {:?}: {e:?}", idx.name));
        assert_eq!(
            got_prefix, want_prefix,
            "ordered index {:?} prefix {pick:?} mismatch",
            idx.name
        );
        queries += 1;

        let lo_idx = rng.gen_usize(non_null_c0.len());
        let hi_idx = rng.gen_usize(non_null_c0.len());
        let (lo_v, hi_v) = if lo_idx <= hi_idx {
            (&non_null_c0[lo_idx], &non_null_c0[hi_idx])
        } else {
            (&non_null_c0[hi_idx], &non_null_c0[lo_idx])
        };
        let lo_bound = if rng.gen_usize(2) == 0 {
            Bound::Included(lo_v)
        } else {
            Bound::Excluded(lo_v)
        };
        let hi_bound = if rng.gen_usize(2) == 0 {
            Bound::Included(hi_v)
        } else {
            Bound::Excluded(hi_v)
        };
        let range = KeyRange::index(&key_cols, &[], lo_bound, hi_bound)
            .unwrap_or_else(|e| panic!("KeyRange::index {:?}: {e:?}", idx.name));
        let limit_n = 1 + rng.gen_usize(5);
        let want_range: Vec<(Vec<Value>, RowId)> = expected
            .iter()
            .filter(|(k, _, _)| range.contains(k))
            .take(limit_n)
            .map(|(_, t, r)| (t.clone(), *r))
            .collect();
        let got_range = tx
            .index_entries(idx.id, &range, Some(limit_n))
            .unwrap_or_else(|e| panic!("ordered range {:?}: {e:?}", idx.name));
        assert_eq!(
            got_range, want_range,
            "ordered index {:?} range ({lo_bound:?}, {hi_bound:?}) limit {limit_n} mismatch",
            idx.name
        );
        queries += 1;
    }

    // 6. Unique point lookup for a sampled non-NULL tuple.
    if *unique {
        let full_non_null: Vec<&(Key, Vec<Value>, RowId)> = expected
            .iter()
            .filter(|(_, t, _)| !t.iter().any(|v| matches!(v, Value::Null)))
            .collect();
        if !full_non_null.is_empty() {
            let &(_, ref tuple, want_rid) = full_non_null[rng.gen_usize(full_non_null.len())];
            let got = tx
                .get_by_unique(idx.id, tuple)
                .unwrap_or_else(|e| panic!("get_by_unique {:?}: {e:?}", idx.name));
            assert_eq!(
                got.map(|(r, _)| r),
                Some(want_rid),
                "unique index {:?} get_by_unique {tuple:?} mismatch",
                idx.name
            );
            queries += 1;
        }
    }

    queries
}

fn absent_sentinel(ty: DataType) -> Value {
    use rizzdb_core::{Physical, PhysicalType};
    match ty.physical() {
        PhysicalType::I64 => Value::try_from_physical(ty, Physical::I64(-999_999))
            .unwrap_or_else(|| Value::from_physical(ty, Physical::I64(0))),
        PhysicalType::I128 => Value::try_from_physical(ty, Physical::I128(-999_999))
            .unwrap_or_else(|| Value::from_physical(ty, Physical::I128(0))),
        PhysicalType::F64 => Value::float(-9.876_543_21e30),
        PhysicalType::Bool | PhysicalType::Json => Value::Null,
        PhysicalType::Text => Value::text("__rizzdb_oracle_absent_value__"),
        PhysicalType::Bytes => Value::Bytes(std::sync::Arc::from(b"__absent__".as_slice())),
    }
}

fn bitmap_row_code(table_def: &TableDef, idx: &IndexDef, pos: usize, row: &Row) -> Value {
    let spec = &idx.bitmap_positions()[pos];
    let raw = row
        .values()
        .get(spec.column.index())
        .unwrap_or_else(|| table_def.default_of(spec.column));
    match &spec.bands {
        None => raw.clone(),
        Some(b) => b.band_value(raw),
    }
}

fn check_bitmap(
    tx: &Txn<'_>,
    table_def: &TableDef,
    idx: &IndexDef,
    rows: &[(RowId, Row)],
    rng: &mut Rng,
) -> usize {
    let positions = idx.bitmap_positions();
    if positions.is_empty() {
        return 0;
    }
    let mut queries = 0usize;

    // Precompute code per (row, position).
    let row_codes: Vec<Vec<Value>> = rows
        .iter()
        .map(|(_, row)| {
            (0..positions.len())
                .map(|p| bitmap_row_code(table_def, idx, p, row))
                .collect()
        })
        .collect();

    // 1. Single-column plain bitmap: `facet_counts` and `index_lookup`.
    if positions.len() == 1 && positions[0].bands.is_none() {
        let mut by_val: BTreeMap<Value, Vec<(RowId, Row)>> = BTreeMap::new();
        for ((rid, row), codes) in rows.iter().zip(&row_codes) {
            by_val
                .entry(codes[0].clone())
                .or_default()
                .push((*rid, row.clone()));
        }
        let want_counts: Vec<(Value, usize)> =
            by_val.iter().map(|(v, rs)| (v.clone(), rs.len())).collect();
        let got_counts = tx
            .facet_counts(idx.id)
            .unwrap_or_else(|e| panic!("bitmap facet_counts {:?}: {e:?}", idx.name));
        assert_eq!(
            got_counts, want_counts,
            "bitmap index {:?} facet_counts mismatch",
            idx.name
        );
        queries += 1;

        // Sample up to 3 present values + NULL (if present) + absent sentinel.
        let mut probes: Vec<Value> = Vec::new();
        let keys: Vec<Value> = by_val.keys().cloned().collect();
        if keys.iter().any(|v| matches!(v, Value::Null)) {
            probes.push(Value::Null);
        }
        for _ in 0..keys.len().min(3) {
            let v = keys[rng.gen_usize(keys.len())].clone();
            if !probes.contains(&v) {
                probes.push(v);
            }
        }
        let col_ty = table_def.columns[positions[0].column.index()].data_type;
        let sentinel = absent_sentinel(col_ty);
        if !probes.contains(&sentinel) {
            probes.push(sentinel);
        }
        for v in &probes {
            let mut got = tx
                .index_lookup(idx.id, v)
                .unwrap_or_else(|e| panic!("bitmap index_lookup {:?} ({v:?}): {e:?}", idx.name));
            got.sort_by_key(|(rid, _)| *rid);
            let mut want = by_val.get(v).cloned().unwrap_or_default();
            want.sort_by_key(|(rid, _)| *rid);
            assert_eq!(
                got, want,
                "bitmap index {:?} index_lookup({v:?}) mismatch",
                idx.name
            );
            queries += 1;
        }
    }

    // 2. Unfiltered `facet_counts_filtered` across all positions.
    let all_pos: Vec<IndexColumn> = (0..positions.len())
        .map(|p| IndexColumn::new(idx.id, u8::try_from(p).expect("pos fits u8")))
        .collect();
    let req_all = FacetRequest {
        rows: None,
        rows_not: None,
        table: idx.table,
        filters: Vec::new(),
        selections: Vec::new(),
        counts: all_pos.clone(),
    };
    assert_facet_request_matches_scan(tx, idx, rows, &row_codes, &req_all, "unfiltered");
    queries += 1;

    // 3. Randomized filter + disjunctive selection + optional row mask combinations.
    let per_pos_values: Vec<Vec<Value>> = (0..positions.len())
        .map(|p| {
            let mut set: BTreeSet<Value> = row_codes.iter().map(|c| c[p].clone()).collect();
            match &positions[p].bands {
                Some(b) => {
                    for band in 0..=b.len() {
                        set.insert(Value::Int64(i64::try_from(band).unwrap_or(0)));
                    }
                }
                None => {
                    set.insert(absent_sentinel(
                        table_def.columns[positions[p].column.index()].data_type,
                    ));
                }
            }
            set.into_iter().collect()
        })
        .collect();

    for round in 0..2usize {
        let mut pick_vals = |p: usize| -> Vec<Value> {
            let pool = &per_pos_values[p];
            let k = 1 + rng.gen_usize(pool.len().min(3));
            (0..k)
                .map(|_| pool[rng.gen_usize(pool.len())].clone())
                .collect()
        };
        let f_pos = round % positions.len();
        let s_pos = (round + 1) % positions.len();
        let filters = vec![FacetSelect::new(
            idx.id,
            u8::try_from(f_pos).expect("pos fits u8"),
            pick_vals(f_pos),
        )];
        let selections = vec![FacetSelect::new(
            idx.id,
            u8::try_from(s_pos).expect("pos fits u8"),
            pick_vals(s_pos),
        )];

        let (mask_rows, mask_not) = if round == 1 && !rows.is_empty() {
            let mut inc = Candidates::new();
            let mut exc = Candidates::new();
            for (rid, _) in rows {
                if rng.gen_usize(4) != 3 {
                    inc.insert(rid.sequence);
                }
                if rng.gen_usize(5) == 0 {
                    exc.insert(rid.sequence);
                }
            }
            (Some(inc), Some(exc))
        } else {
            (None, None)
        };

        let req = FacetRequest {
            rows: mask_rows,
            rows_not: mask_not,
            table: idx.table,
            filters,
            selections,
            counts: all_pos.clone(),
        };
        assert_facet_request_matches_scan(
            tx,
            idx,
            rows,
            &row_codes,
            &req,
            &format!("filtered round {round}"),
        );
        queries += 2;
    }

    queries
}

fn assert_facet_request_matches_scan(
    tx: &Txn<'_>,
    idx: &IndexDef,
    rows: &[(RowId, Row)],
    row_codes: &[Vec<Value>],
    req: &FacetRequest,
    label: &str,
) {
    let got = tx.facet_counts_filtered(req).unwrap_or_else(|e| {
        panic!(
            "bitmap facet_counts_filtered {:?} ({label}): {e:?}",
            idx.name
        )
    });

    let mut matched_ids: Vec<RowId> = Vec::new();
    let mut col_maps: Vec<BTreeMap<Value, usize>> = vec![BTreeMap::new(); req.counts.len()];

    for ((rid, _), codes) in rows.iter().zip(row_codes) {
        if let Some(mask) = &req.rows
            && !mask.contains(rid.sequence)
        {
            continue;
        }
        if let Some(not) = &req.rows_not
            && not.contains(rid.sequence)
        {
            continue;
        }
        let passes_filters = req
            .filters
            .iter()
            .all(|f| f.values.contains(&codes[usize::from(f.position)]));
        if !passes_filters {
            continue;
        }
        let sel_hits: Vec<bool> = req
            .selections
            .iter()
            .map(|s| s.values.contains(&codes[usize::from(s.position)]))
            .collect();
        if sel_hits.iter().all(|&h| h) {
            matched_ids.push(*rid);
        }
        for (c_idx, ic) in req.counts.iter().enumerate() {
            let passes_other_sels = req
                .selections
                .iter()
                .zip(&sel_hits)
                .all(|(s, &hit)| hit || (s.index == ic.index && s.position == ic.position));
            if passes_other_sels {
                *col_maps[c_idx]
                    .entry(codes[usize::from(ic.position)].clone())
                    .or_default() += 1;
            }
        }
    }

    let want_cols: Vec<Vec<(Value, usize)>> = col_maps
        .into_iter()
        .map(|m| m.into_iter().collect())
        .collect();
    assert_eq!(
        (got.matched, got.columns),
        (matched_ids.len(), want_cols),
        "bitmap index {:?} facet_counts_filtered ({label}) mismatch",
        idx.name
    );

    if !req.filters.is_empty() || !req.selections.is_empty() {
        matched_ids.sort();
        if let Some(exact) = tx.try_facet_matched_rows(req).unwrap_or_else(|e| {
            panic!(
                "bitmap try_facet_matched_rows {:?} ({label}): {e:?}",
                idx.name
            )
        }) {
            let mut got_exact: Vec<RowId> = exact.iter().map(RowId::new).collect();
            got_exact.sort();
            assert_eq!(
                got_exact, matched_ids,
                "bitmap index {:?} try_facet_matched_rows ({label}) mismatch",
                idx.name
            );
        }
        let got_ids = tx.facet_candidate_ids(req, false).unwrap_or_else(|e| {
            panic!("bitmap facet_candidate_ids {:?} ({label}): {e:?}", idx.name)
        });
        let got_set: BTreeSet<RowId> = got_ids.iter().copied().collect();
        for rid in &matched_ids {
            assert!(
                got_set.contains(rid),
                "bitmap index {:?} facet_candidate_ids ({label}) missed matching row {rid:?}",
                idx.name
            );
        }
    }
}

fn eval_json_scalar_row(val: &Value, path: &str) -> Option<Value> {
    let Value::Json(j) = val else {
        return None;
    };
    json_extract_scalar(j, path).ok().flatten()
}

fn match_json_values_scan(val: &Value, path: &str, values: &[Value]) -> bool {
    let Value::Json(j) = val else {
        return false;
    };
    if let Some(sv) = eval_json_scalar_row(val, path) {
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

fn match_json_range_scan(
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

fn check_json_bitmap(
    tx: &Txn<'_>,
    table_def: &TableDef,
    idx: &IndexDef,
    column: ColumnId,
    rows: &[(RowId, Row)],
    rng: &mut Rng,
) -> usize {
    let mut queries = 0usize;

    // Discover observed scalar paths and values directly from the scanned rows.
    let mut path_values: BTreeMap<String, BTreeSet<Value>> = BTreeMap::new();
    let mut numeric_paths: BTreeMap<String, (DataType, BTreeSet<Value>)> = BTreeMap::new();
    for (_, row) in rows {
        if let Value::Json(j) = row.slot(table_def, column)
            && let Ok(pairs) = json_flatten_scalars(j, MAX_JSON_FLATTEN_DEPTH)
        {
            for (path, val) in pairs {
                if path.is_empty() || matches!(val, Value::Null) {
                    continue;
                }
                match &val {
                    Value::Int64(_) => {
                        let e = numeric_paths
                            .entry(path.clone())
                            .or_insert_with(|| (DataType::Int64, BTreeSet::new()));
                        if e.0 == DataType::Int64 {
                            e.1.insert(val.clone());
                        }
                    }
                    Value::Float64(_) => {
                        let e = numeric_paths
                            .entry(path.clone())
                            .or_insert_with(|| (DataType::Float64, BTreeSet::new()));
                        if e.0 == DataType::Float64 {
                            e.1.insert(val.clone());
                        }
                    }
                    _ => {}
                }
                path_values.entry(path).or_default().insert(val);
            }
        }
    }

    let check_eval = |preds: &[JsonBitmapPred<'_>], label: &str| {
        let got_cands = tx
            .json_bitmap_eval(idx.id, preds)
            .unwrap_or_else(|e| panic!("json_bitmap_eval {:?} ({label}): {e:?}", idx.name));
        let mut got: Vec<RowId> = got_cands.iter().map(RowId::new).collect();
        got.sort();
        let mut want: Vec<RowId> = rows
            .iter()
            .filter(|(_, row)| {
                let col_val = row.slot(table_def, column);
                preds.iter().all(|p| match p {
                    JsonBitmapPred::Values { path, values } => {
                        match_json_values_scan(col_val, path, values)
                    }
                    JsonBitmapPred::Range {
                        path,
                        target_type,
                        range,
                    } => match_json_range_scan(col_val, path, *target_type, range),
                })
            })
            .map(|(rid, _)| *rid)
            .collect();
        want.sort();
        assert_eq!(
            got, want,
            "json bitmap {:?} json_bitmap_eval ({label}) mismatch",
            idx.name
        );
    };

    // 1. Empty predicate (all live docs) and absent path predicate.
    check_eval(&[], "empty preds");
    let absent_val = [Value::text("__rizzdb_oracle_absent__")];
    check_eval(
        &[JsonBitmapPred::Values {
            path: "__absent_path__",
            values: &absent_val,
        }],
        "absent path",
    );
    queries += 2;

    let paths: Vec<String> = path_values.keys().cloned().collect();

    // 2. Single-path `Values` queries (present single, present multi + absent sentinel).
    let mut picked_paths: Vec<(String, Vec<Value>)> = Vec::new();
    for p in paths.iter().take(3) {
        let vals: Vec<Value> = path_values[p].iter().cloned().collect();
        if vals.is_empty() {
            continue;
        }
        let v0 = vals[rng.gen_usize(vals.len())].clone();
        check_eval(
            &[JsonBitmapPred::Values {
                path: p,
                values: std::slice::from_ref(&v0),
            }],
            &format!("single value path={p}"),
        );
        queries += 1;

        let mut multi = vec![v0];
        if vals.len() > 1 {
            multi.push(vals[rng.gen_usize(vals.len())].clone());
        }
        multi.push(Value::text("__rizzdb_oracle_absent__"));
        check_eval(
            &[JsonBitmapPred::Values {
                path: p,
                values: &multi,
            }],
            &format!("multi value path={p}"),
        );
        queries += 1;
        picked_paths.push((p.clone(), multi));
    }

    // 3. Numeric `Range` predicate (inclusive/exclusive bounds).
    let mut picked_range: Option<(String, DataType, ValueRange)> = None;
    if let Some((np, (ty, nvals))) = numeric_paths.iter().next() {
        let list: Vec<Value> = nvals.iter().cloned().collect();
        if !list.is_empty() {
            let a = rng.gen_usize(list.len());
            let b = rng.gen_usize(list.len());
            let (lo, hi) = if a <= b {
                (list[a].clone(), list[b].clone())
            } else {
                (list[b].clone(), list[a].clone())
            };
            let range = ValueRange {
                column,
                lower: if rng.gen_usize(2) == 0 {
                    Bound::Included(lo)
                } else {
                    Bound::Excluded(lo)
                },
                upper: if rng.gen_usize(2) == 0 {
                    Bound::Included(hi)
                } else {
                    Bound::Excluded(hi)
                },
            };
            check_eval(
                &[JsonBitmapPred::Range {
                    path: np,
                    target_type: *ty,
                    range: &range,
                }],
                &format!("range path={np}"),
            );
            queries += 1;
            picked_range = Some((np.clone(), *ty, range));
        }
    }

    // 4. Multi-predicate conjunction (`Values` + `Values`, and `Values` + `Range`).
    if picked_paths.len() >= 2 {
        check_eval(
            &[
                JsonBitmapPred::Values {
                    path: &picked_paths[0].0,
                    values: &picked_paths[0].1,
                },
                JsonBitmapPred::Values {
                    path: &picked_paths[1].0,
                    values: &picked_paths[1].1,
                },
            ],
            "two-path values conjunction",
        );
        queries += 1;
    }
    if let (Some((p0, v0)), Some((np, ty, range))) = (picked_paths.first(), &picked_range) {
        check_eval(
            &[
                JsonBitmapPred::Values {
                    path: p0,
                    values: v0,
                },
                JsonBitmapPred::Range {
                    path: np,
                    target_type: *ty,
                    range,
                },
            ],
            "values + range conjunction",
        );
        queries += 1;
    }

    // 5. `json_bitmap_facet_counts`: unfiltered and filtered with disjunctive selections & masks.
    let count_paths: Vec<String> = paths.iter().take(3).cloned().collect();
    if !count_paths.is_empty() {
        assert_json_facets_match_scan(
            tx,
            table_def,
            idx,
            column,
            rows,
            None,
            None,
            &[],
            &[],
            &count_paths,
            "unfiltered",
        );
        queries += 1;

        let ranges: Vec<(String, DataType, ValueRange)> = picked_range.into_iter().collect();
        let selections: Vec<(String, Vec<Value>)> = picked_paths.into_iter().take(2).collect();
        let mut base = Candidates::new();
        let mut base_not = Candidates::new();
        for (rid, _) in rows {
            if rng.gen_usize(4) != 0 {
                base.insert(rid.sequence);
            }
            if rng.gen_usize(6) == 0 {
                base_not.insert(rid.sequence);
            }
        }
        assert_json_facets_match_scan(
            tx,
            table_def,
            idx,
            column,
            rows,
            Some(&base),
            Some(&base_not),
            &ranges,
            &selections,
            &count_paths,
            "filtered + masked",
        );
        queries += 1;
    }

    queries
}

#[allow(clippy::too_many_arguments)]
fn assert_json_facets_match_scan(
    tx: &Txn<'_>,
    table_def: &TableDef,
    idx: &IndexDef,
    column: ColumnId,
    rows: &[(RowId, Row)],
    base: Option<&Candidates>,
    base_not: Option<&Candidates>,
    ranges: &[(String, DataType, ValueRange)],
    selections: &[(String, Vec<Value>)],
    counts: &[String],
    label: &str,
) {
    let got = tx
        .json_bitmap_facet_counts(idx.id, base, base_not, ranges, selections, counts)
        .unwrap_or_else(|e| panic!("json_bitmap_facet_counts {:?} ({label}): {e:?}", idx.name));

    let mut want_matched = 0usize;
    let mut maps: Vec<BTreeMap<Value, usize>> = vec![BTreeMap::new(); counts.len()];

    for (rid, row) in rows {
        if let Some(b) = base
            && !b.contains(rid.sequence)
        {
            continue;
        }
        if let Some(not) = base_not
            && not.contains(rid.sequence)
        {
            continue;
        }
        let col_val = row.slot(table_def, column);
        if !ranges
            .iter()
            .all(|(p, ty, r)| match_json_range_scan(col_val, p, *ty, r))
        {
            continue;
        }
        let sel_hits: Vec<bool> = selections
            .iter()
            .map(|(p, vals)| match_json_values_scan(col_val, p, vals))
            .collect();
        if sel_hits.iter().all(|&m| m) {
            want_matched += 1;
        }
        for (map, path) in maps.iter_mut().zip(counts) {
            let norm = path.strip_prefix("$.").unwrap_or(path);
            let meets_others = selections
                .iter()
                .zip(&sel_hits)
                .all(|((sp, _), &m)| m || sp.strip_prefix("$.").unwrap_or(sp) == norm);
            if meets_others && let Some(sv) = eval_json_scalar_row(col_val, path) {
                *map.entry(sv).or_default() += 1;
            }
        }
    }

    let want_cols: Vec<Vec<(Value, usize)>> = maps
        .into_iter()
        .map(|m| m.into_iter().filter(|(_, n)| *n > 0).collect())
        .collect();
    assert_eq!(
        (got.matched, got.columns),
        (want_matched, want_cols),
        "json bitmap {:?} json_bitmap_facet_counts ({label}) mismatch",
        idx.name
    );
}

fn append_fts_col(row: &Row, col: ColumnId, dst: &mut String) {
    match row.values().get(col.index()) {
        Some(Value::Text(s)) => {
            if !s.is_empty() {
                if !dst.is_empty() {
                    dst.push(' ');
                }
                dst.push_str(s);
            }
        }
        Some(Value::Json(j)) => {
            let _ = rizzdb_core::json_for_each_scalar(j, MAX_JSON_FLATTEN_DEPTH, |_path, sv| {
                if let rizzdb_core::JsonScalarRef::Text(s) = sv
                    && !s.is_empty()
                {
                    if !dst.is_empty() {
                        dst.push(' ');
                    }
                    dst.push_str(s);
                }
            });
        }
        _ => {}
    }
}

fn check_fulltext(
    tx: &Txn<'_>,
    idx: &IndexDef,
    columns: &[ColumnId],
    rows: &[(RowId, Row)],
    rng: &mut Rng,
) -> usize {
    let mut queries = 0usize;

    // Build an independent reference `FtsIndex` directly from the scanned rows at this snapshot,
    // mapping arbitrary 64-bit `RowId`s to dense local `u32` doc IDs so the oracle stays valid
    // beyond `u32::MAX`.
    let mut ref_idx = FtsIndex::new();
    let mut local_to_row: Vec<RowId> = Vec::with_capacity(rows.len());
    let mut row_to_local: BTreeMap<u64, u32> = BTreeMap::new();
    let mut all_terms: BTreeSet<String> = BTreeSet::new();
    let mut phrases: Vec<(String, String)> = Vec::new();
    let mut co_pairs: Vec<(String, String)> = Vec::new();

    let mut title = String::new();
    let mut body = String::new();

    for (rid, row) in rows {
        let local = u32::try_from(local_to_row.len()).expect("oracle scan fits u32");
        local_to_row.push(*rid);
        row_to_local.insert(rid.sequence, local);

        title.clear();
        body.clear();
        if let Some(&c0) = columns.first() {
            append_fts_col(row, c0, &mut title);
        }
        for &c in columns.iter().skip(1) {
            append_fts_col(row, c, &mut body);
        }
        ref_idx.insert_doc(local, &title, &body);

        let title_toks = tokenize(&title, false);
        let body_toks = tokenize(&body, false);
        for t in title_toks.iter().chain(&body_toks) {
            all_terms.insert(t.clone());
        }
        if phrases.len() < 16 {
            for w in title_toks.windows(2) {
                if w[0] != w[1] {
                    phrases.push((w[0].clone(), w[1].clone()));
                    break;
                }
            }
            for w in body_toks.windows(2) {
                if w[0] != w[1] {
                    phrases.push((w[0].clone(), w[1].clone()));
                    break;
                }
            }
        }
        if co_pairs.len() < 16 {
            let mut combined = title_toks.iter().chain(&body_toks);
            if let Some(first) = combined.next()
                && let Some(second) = combined.find(|t| *t != first)
            {
                co_pairs.push((first.clone(), second.clone()));
            }
        }
    }

    let check_query = |query: &str, within: Option<&Candidates>, limit: usize, label: &str| {
        let within_local = within.map(|w| {
            let mut bm = roaring::RoaringBitmap::new();
            for seq in w.iter() {
                if let Some(&loc) = row_to_local.get(&seq) {
                    bm.insert(loc);
                }
            }
            bm
        });
        let want = ref_idx
            .search(
                query,
                within_local.as_ref(),
                limit,
                &Unmetered { micros: 0 },
            )
            .unwrap_or_else(|e| panic!("ref fts search {:?} ({query:?}): {e:?}", idx.name));
        let got = tx
            .fts_search(&idx.name, query, within, limit)
            .unwrap_or_else(|e| panic!("fts_search {:?} ({query:?}, {label}): {e:?}", idx.name));

        assert_eq!(
            got.total_hits, want.total_hits,
            "fts {:?} ({query:?}, {label}) total_hits mismatch",
            idx.name
        );
        assert_eq!(
            got.used_typo_fallback, want.used_typo_fallback,
            "fts {:?} ({query:?}, {label}) used_typo_fallback mismatch",
            idx.name
        );

        let mut got_matched: Vec<RowId> = got.matched.iter().map(RowId::new).collect();
        got_matched.sort();
        let mut want_matched: Vec<RowId> = want
            .matched
            .iter()
            .map(|loc| local_to_row[loc as usize])
            .collect();
        want_matched.sort();
        assert_eq!(
            got_matched, want_matched,
            "fts {:?} ({query:?}, {label}) matched RowId set mismatch",
            idx.name
        );

        // Verify top-K scores and ranking against full-scan reference BM25.
        let want_top: Vec<(RowId, f32)> = want
            .top_docs
            .iter()
            .map(|&(loc, sc)| (local_to_row[loc as usize], sc))
            .collect();
        let got_top: Vec<(RowId, f32)> = got
            .ids
            .iter()
            .zip(&got.rows)
            .map(|(&rid, &(sc, _))| (rid, sc))
            .collect();
        assert_fts_top_k_equivalent(
            &idx.name,
            query,
            label,
            &got_top,
            &want_top,
            &ref_idx,
            &row_to_local,
            within_local.as_ref(),
        );

        // Also check `fts_rank_scored` (the Block-Max WAND / no-payload fast path).
        let got_ranked = tx
            .fts_rank_scored(&idx.name, query, within, limit)
            .unwrap_or_else(|e| {
                panic!("fts_rank_scored {:?} ({query:?}, {label}): {e:?}", idx.name)
            });
        assert_fts_top_k_equivalent(
            &idx.name,
            query,
            &format!("{label} (rank_scored)"),
            &got_ranked,
            &want_top,
            &ref_idx,
            &row_to_local,
            within_local.as_ref(),
        );
    };

    let terms: Vec<String> = all_terms.into_iter().collect();
    let full_limit = rows.len().saturating_add(16);

    // 1. Absent term query.
    check_query("zzzz_rizzdb_oracle_absent_term", None, 16, "absent term");
    queries += 2;

    // 2. Single present term (full limit + tight top-K limit).
    if !terms.is_empty() {
        let t0 = &terms[rng.gen_usize(terms.len())];
        check_query(t0, None, full_limit, "single term full");
        check_query(t0, None, 3, "single term top-3");
        queries += 4;

        // 3. Typo-1 query for a term of length >= 5 (exercises edit-distance-1 fallback).
        if let Some(long_t) = terms.iter().find(|t| t.len() >= 5 && t.is_ascii()) {
            let mut bytes = long_t.as_bytes().to_vec();
            bytes[2] = if bytes[2] == b'z' { b'q' } else { b'z' };
            if let Ok(typo_q) = String::from_utf8(bytes) {
                check_query(&typo_q, None, 16, "typo-1 query");
                queries += 2;
            }
        }

        // 4. Filtered search (`within` subset).
        if !rows.is_empty() {
            let mut within = Candidates::new();
            for (rid, _) in rows {
                if rng.gen_usize(2) == 0 {
                    within.insert(rid.sequence);
                }
            }
            let t1 = &terms[rng.gen_usize(terms.len())];
            check_query(t1, Some(&within), 8, "filtered single term");
            queries += 2;
        }
    }

    // 5. Multi-term conjunction.
    if !co_pairs.is_empty() {
        let (a, b) = &co_pairs[rng.gen_usize(co_pairs.len())];
        let q = format!("{a} {b}");
        check_query(&q, None, 16, "multi-term AND");
        queries += 2;
    }

    // 6. Exact phrase query.
    if !phrases.is_empty() {
        let (a, b) = &phrases[rng.gen_usize(phrases.len())];
        let q = format!("\"{a} {b}\"");
        check_query(&q, None, 16, "exact phrase");
        queries += 2;
    }

    queries
}

#[allow(clippy::too_many_arguments)]
fn assert_fts_top_k_equivalent(
    index_name: &str,
    query: &str,
    label: &str,
    got: &[(RowId, f32)],
    want: &[(RowId, f32)],
    ref_idx: &FtsIndex,
    row_to_local: &BTreeMap<u64, u32>,
    within_local: Option<&roaring::RoaringBitmap>,
) {
    assert_eq!(
        got.len(),
        want.len(),
        "fts {index_name:?} ({query:?}, {label}) top-K len mismatch: got={got:?}, want={want:?}"
    );
    if got.is_empty() {
        return;
    }
    const EPS: f32 = 1e-4;
    // Scores must be monotonically non-increasing and match the reference score sequence within EPS.
    for w in got.windows(2) {
        assert!(
            w[0].1 + EPS >= w[1].1,
            "fts {index_name:?} ({query:?}, {label}) top-K not sorted descending: {got:?}"
        );
    }
    for (i, (&(_, g_sc), &(_, w_sc))) in got.iter().zip(want).enumerate() {
        assert!(
            (g_sc - w_sc).abs() <= EPS,
            "fts {index_name:?} ({query:?}, {label}) rank {i} score mismatch: got={g_sc}, want={w_sc} (got={got:?}, want={want:?})"
        );
    }
    // Check that every returned RowId is distinct and matches its reference BM25 score (allowing
    // arbitrary tie-break order only among documents with equal scores within EPS).
    let mut seen = BTreeSet::new();
    let all_ref = ref_idx
        .search(query, within_local, usize::MAX, &Unmetered { micros: 0 })
        .expect("ref full scores");
    let ref_score_by_local: BTreeMap<u32, f32> = all_ref.top_docs.into_iter().collect();
    for &(rid, g_sc) in got {
        assert!(
            seen.insert(rid),
            "fts {index_name:?} ({query:?}, {label}) duplicate RowId {rid:?} in top-K"
        );
        let loc = row_to_local.get(&rid.sequence).unwrap_or_else(|| {
            panic!("fts {index_name:?} ({query:?}, {label}) returned non-existent RowId {rid:?}")
        });
        let ref_sc = ref_score_by_local.get(loc).unwrap_or_else(|| {
            panic!("fts {index_name:?} ({query:?}, {label}) returned non-matching RowId {rid:?}")
        });
        assert!(
            (g_sc - *ref_sc).abs() <= EPS,
            "fts {index_name:?} ({query:?}, {label}) RowId {rid:?} score mismatch: got={g_sc}, ref={ref_sc}"
        );
    }
}
