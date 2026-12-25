//! Facet query planning, banded range selection, and ordered-index range resolution (`ADR-0032`).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

use rizzdb_core::profile::{self, Phase};
use rizzdb_core::{
    Bands, ColumnId, DataType, Error, IndexDef, IndexId, Result, RowId, TableDef, TableStorage,
    Value, ValueRange,
};
use rizzdb_txn::{Candidates, FacetRequest, FacetSelect, IndexColumn};

use crate::cost::{BitmapCostInput, choose_bitmap_vs_scan};
use crate::facets::support::{
    BitmapCond, bitmap_index_on, equality_condition, expr_text, position_on,
};
use crate::reader::Reader;
use crate::{BoundExpr, CmpOp, Query};

use super::{FacetBy, FacetPath, FacetPlan, FacetQuery};

pub(super) fn invalid(message: String) -> Error {
    Error::InvalidQuery { message }
}

impl FacetPlan {
    /// The bands of `c` if it is addressed by band.
    pub(super) fn bands(&self, c: ColumnId) -> Option<&Bands> {
        self.banded.get(&c).map(|(_, _, b)| b)
    }

    /// A value of column `c` as the query compares it: its band if `c` is addressed by band.
    pub(super) fn code(&self, c: ColumnId, v: Value) -> Value {
        match self.bands(c) {
            Some(b) => b.band_value(&v),
            None => v,
        }
    }

    pub(super) fn has_json_facets(&self) -> bool {
        !self.json_selections.is_empty()
            || !self.json_counts.is_empty()
            || !self.json_ranges.is_empty()
    }
}

pub(super) fn plan_facets(reader: &impl Reader, q: &FacetQuery) -> Result<FacetPlan> {
    let st = reader.statement();
    let table = reader.table_id(&q.table)?;
    let def = reader.table_def(table)?;
    let indexes = reader.indexes_of(table);
    let mut query = Query::table(&q.table);
    query.filter.clone_from(&q.filter);
    let filter = query
        .bind(&def)?
        .filter
        .map(crate::facets::support::simplify_expr);
    st.check_cancel()?;
    let column = |name: &str| {
        def.live_column_named(name)
            .ok_or_else(|| Error::UnknownColumnName {
                name: name.to_owned(),
            })
    };
    // One mode per column: a column used both by value and by band is refused, on every path.
    let mut by: BTreeMap<&str, FacetBy> = BTreeMap::new();
    let uses = q
        .selections
        .iter()
        .map(|(c, _, b)| (c, *b))
        .chain(q.counts.iter().map(|(c, b)| (c, *b)));
    for (name, b) in uses {
        if *by.entry(name.as_str()).or_insert(b) != b {
            return Err(invalid(format!(
                "column {name:?} is used both by value and by band in one facet query"
            )));
        }
    }
    // The columns addressed by band, each resolved to the lowest position that bands it; on
    // every path, since the scan path has no bounds of its own.
    let mut banded = BTreeMap::new();
    for name in q.banded() {
        let c = column(name)?;
        let (index, position) = position_on(&indexes, c, true).ok_or_else(|| {
            invalid(format!(
                "column {name:?} has no banded bitmap index position for a band selection or count"
            ))
        })?;
        let bands = index.bitmap_positions()[usize::from(position)]
            .bands
            .clone()
            .expect("a banded position");
        banded.insert(c, (index.clone(), position, bands));
    }
    // The filter's conjuncts: exactly answered by a bitmap index (an equality or an `OR` of
    // equalities on a column a bitmap index holds, of an index type: `is_index_type`), or
    // residual. A column addressed by band keeps its raw conjuncts residual: one column
    // through two positions is not one request (engine rule), and its other uses are by band.
    let mut conds = Vec::new();
    let mut rest = Vec::new();
    for e in filter
        .as_ref()
        .map(BoundExpr::conjuncts)
        .unwrap_or_default()
    {
        let exact = equality_condition(&def, e).and_then(|(c, values)| {
            if banded.contains_key(&c) {
                return None;
            }
            let (index, position) = bitmap_index_on(&def, &indexes, c)?;
            def.columns[c.index()]
                .data_type
                .is_key_type()
                .then(|| BitmapCond {
                    index: index.clone(),
                    position,
                    values,
                })
        });
        match exact {
            Some(cond) => conds.push(cond),
            None => rest.push(e.clone()),
        }
    }
    // Range conjuncts an ordered index answers become a row set (its entries in the range, no
    // row read), so the request stays on the bitmap path.
    // ADR-0044: range conjuncts on a column a banded position holds become a condition on
    // the bands they touch, and the edge bands' rows outside the range are left out.
    let (band_conds, band_out) = if q.force.is_none() {
        // A column the request reaches by value (an equality, a selection, a count) keeps
        // its range off the bands: one column through two positions is not one request.
        let mut taken: BTreeSet<ColumnId> = conds.iter().map(BitmapCond::column).collect();
        for (name, b) in q
            .selections
            .iter()
            .map(|(c, _, b)| (c, *b))
            .chain(q.counts.iter().map(|(c, b)| (c, *b)))
        {
            if b == FacetBy::Value {
                taken.insert(column(name)?);
            }
        }
        banded_ranges(reader, &def, &indexes, &conds, &taken, &mut rest)?
    } else {
        (Vec::new(), None)
    };
    let mut ranged = if q.force.is_none() {
        ordered_ranges(reader, &def, &indexes, &conds, &mut rest)?
    } else {
        RangeRows::default()
    };
    conds.extend(band_conds);
    if let Some(out) = band_out {
        ranged.rows_not = Some(match ranged.rows_not.take() {
            Some(prev) => prev.or(&out),
            None => out,
        });
    }
    let residual = rizzdb_sql::combine_conjuncts(rest.into_iter().collect());
    let mut selections: Vec<(ColumnId, Vec<Value>)> = Vec::new();
    for (name, values, _) in &q.selections {
        let c = column(name)?;
        let data_type = def.columns[c.index()].data_type;
        match banded.get(&c) {
            Some((_, _, b)) => {
                if let Some(v) = values.iter().find(|v| {
                    !matches!(v, Value::Int64(n) if usize::try_from(*n).is_ok_and(|n| n <= b.len()))
                }) {
                    return Err(invalid(format!(
                        "{v:?} is not a band of column {name:?} (bands 0..={})",
                        b.len()
                    )));
                }
            }
            None => {
                if let Some(v) = values.iter().find(|v| !data_type.admits(v)) {
                    return Err(invalid(format!("{v:?} is not a value of column {name:?}")));
                }
            }
        }
        if selections.iter().any(|(x, _)| *x == c) {
            return Err(invalid(format!("two selections on column {name:?}")));
        }
        selections.push((c, values.clone()));
    }
    let counts = q
        .counts
        .iter()
        .map(|(name, _)| column(name))
        .collect::<Result<Vec<_>>>()?;
    // Bind JSON path selections, counts, and typed range filters (`ADR-0049`).
    let json_col = |name: &str| -> Result<ColumnId> {
        let c = column(name)?;
        if def.columns[c.index()].data_type != DataType::Json {
            return Err(invalid(format!("column {name:?} is not of type Json")));
        }
        Ok(c)
    };
    let norm_json_path = |raw: &str| -> Result<String> {
        let p = raw.strip_prefix("$.").unwrap_or(raw);
        if p.is_empty() {
            return Err(invalid("empty JSON facet path".to_owned()));
        }
        Ok(p.to_owned())
    };
    let mut json_selections: Vec<(ColumnId, String, Vec<Value>)> =
        Vec::with_capacity(q.json_selections.len());
    for (col_name, raw_path, values) in &q.json_selections {
        let c = json_col(col_name)?;
        let path = norm_json_path(raw_path)?;
        if json_selections
            .iter()
            .any(|(x, p, _)| *x == c && *p == path)
        {
            return Err(invalid(format!(
                "two selections on JSON path {col_name}.{path}"
            )));
        }
        json_selections.push((c, path, values.clone()));
    }
    let mut json_counts: Vec<(ColumnId, String)> = Vec::with_capacity(q.json_counts.len());
    for (col_name, raw_path) in &q.json_counts {
        let c = json_col(col_name)?;
        let path = norm_json_path(raw_path)?;
        json_counts.push((c, path));
    }
    let mut json_ranges: Vec<(ColumnId, String, DataType, ValueRange)> =
        Vec::with_capacity(q.json_ranges.len());
    for jr in &q.json_ranges {
        let c = json_col(&jr.column)?;
        let path = norm_json_path(&jr.path)?;
        if !matches!(
            jr.target_type,
            DataType::Int64 | DataType::Float64 | DataType::Text | DataType::Bool
        ) {
            return Err(invalid(format!(
                "unsupported JSON range target type {:?}",
                jr.target_type
            )));
        }
        for b in [&jr.lower, &jr.upper] {
            if let Bound::Included(v) | Bound::Excluded(v) = b
                && !jr.target_type.admits(v)
            {
                return Err(invalid(format!(
                    "{v:?} is not admitted by JSON range type {:?}",
                    jr.target_type
                )));
            }
        }
        json_ranges.push((
            c,
            path,
            jr.target_type,
            ValueRange {
                column: c,
                lower: jr.lower.clone(),
                upper: jr.upper.clone(),
            },
        ));
    }
    let mut json_cols_used: BTreeSet<ColumnId> = BTreeSet::new();
    for (c, _, _) in &json_selections {
        json_cols_used.insert(*c);
    }
    for (c, _) in &json_counts {
        json_cols_used.insert(*c);
    }
    for (c, _, _, _) in &json_ranges {
        json_cols_used.insert(*c);
    }
    let mut json_indexes: BTreeMap<ColumnId, IndexId> = BTreeMap::new();
    for &c in &json_cols_used {
        if let Some(idx) = indexes
            .iter()
            .filter(|i| i.json_bitmap_column() == Some(c))
            .min_by_key(|i| i.id)
        {
            json_indexes.insert(c, idx.id);
        }
    }
    let has_json_facets = !json_cols_used.is_empty();
    let json_indexed = json_cols_used.iter().all(|c| json_indexes.contains_key(c));
    // A column's position: the banded one it resolved to, else the lowest unbanded one.
    let position_of = |c: ColumnId| match banded.get(&c) {
        Some((index, p, _)) => Some(IndexColumn::new(index.id, *p)),
        None => bitmap_index_on(&def, &indexes, c).map(|(i, p)| IndexColumn::new(i.id, p)),
    };
    // Collect the full-text match as row sequences.
    let rows = match &q.text {
        Some((index, text)) => {
            let hits = reader.fts_search(index, text, None, 0)?;
            if hits.table_def.id != table {
                return Err(invalid(format!(
                    "fulltext index {index:?} is not an index of {:?}",
                    def.name
                )));
            }
            Some(hits.matched)
        }
        None => None,
    };
    let rows = match (rows, ranged.rows) {
        (Some(a), Some(b)) => Some(a.and(&b)),
        (a, b) => a.or(b),
    };
    let rows_not = ranged.rows_not;
    let request_raw = (|| {
        Some(FacetRequest {
            rows: rows.clone(),
            rows_not: rows_not.clone(),
            table,
            filters: conds.iter().map(BitmapCond::select).collect(),
            selections: selections
                .iter()
                .map(|(c, values)| {
                    let at = position_of(*c)?;
                    Some(FacetSelect::new(at.index, at.position, values.clone()))
                })
                .collect::<Option<_>>()?,
            counts: counts
                .iter()
                .map(|c| position_of(*c))
                .collect::<Option<_>>()?,
        })
    })();
    let scalar_all_indexed = request_raw.is_some();
    // A request naming no scalar index is omitted unless forced on a scalar-only query.
    let request = request_raw.filter(|r| {
        (q.force.is_some() && !has_json_facets)
            || !(r.filters.is_empty() && r.counts.is_empty() && r.selections.is_empty())
    });
    let mut needed: Vec<ColumnId> = selections.iter().map(|(c, _)| *c).collect();
    needed.extend(&counts);
    needed.extend(&json_cols_used);
    if let Some(f) = &filter {
        f.columns(&mut needed);
    }
    needed.sort_unstable();
    needed.dedup();
    let mut estimate = None;
    let can_bitmap = if has_json_facets {
        scalar_all_indexed && json_indexed
    } else {
        request.is_some()
    };
    let path = match (q.force, can_bitmap, &request) {
        (Some(FacetPath::Bitmap), false, _) => {
            return Err(invalid(format!(
                "a selection or counted column of {:?} has no bitmap index",
                def.name
            )));
        }
        (Some(FacetPath::Fetch), _, None) if !has_json_facets || !json_indexed => {
            return Err(invalid(format!(
                "a selection or counted column of {:?} has no bitmap index",
                def.name
            )));
        }
        (Some(FacetPath::Bitmap), true, _) if residual.is_some() => {
            return Err(invalid(format!(
                "the bitmap facet path cannot answer the filter conjunct {}",
                expr_text(&def, residual.as_ref().expect("a residual"))
            )));
        }
        (Some(path), _, _) => path,
        (None, true, _) if residual.is_none() => FacetPath::Bitmap,
        (None, _, None) => FacetPath::Scan,
        (None, _, Some(r)) => {
            estimate = reader.facet_candidates_estimate(r);
            let mut filter_conjuncts = 0usize;
            if let Some(f) = &filter {
                f.for_each_conjunct(&mut |_| filter_conjuncts += 1);
            }
            let within = estimate.is_some_and(|e| {
                choose_bitmap_vs_scan(BitmapCostInput {
                    storage: def.storage,
                    rows: e.rows,
                    candidates: e.candidates,
                    scan_cols: needed.len(),
                    fetch_cols: needed.len(),
                    filter_conjuncts,
                    residual_conjuncts: filter_conjuncts,
                    is_facet_fetch: true,
                })
            });
            if within {
                FacetPath::Fetch
            } else {
                FacetPath::Scan
            }
        }
    };
    Ok(FacetPlan {
        table,
        def,
        filter,
        conds,
        residual,
        selections,
        counts,
        json_selections,
        json_counts,
        json_ranges,
        json_indexes,
        json_indexed,
        banded,
        request,
        needed,
        path,
        forced: q.force.is_some(),
        estimate,
        rows,
        rows_not,
    })
}

/// The range conjuncts (`<`, `<=`, `>`, `>=`) of `rest` on `c`, taken out: their bounds,
/// tightened.
pub(super) fn take_range(
    rest: &mut Vec<BoundExpr>,
    c: ColumnId,
    col_type: rizzdb_core::DataType,
) -> (std::ops::Bound<Value>, std::ops::Bound<Value>) {
    use std::ops::Bound;
    let (mut lower, mut upper) = (Bound::Unbounded, Bound::Unbounded);
    rest.retain(|e| {
        let Some((x, op, v)) = e.as_column_cmp() else {
            return true;
        };
        if x != c || !col_type.admits(v) {
            return true;
        }
        let (l, u) = match op {
            CmpOp::Gt => (Bound::Excluded(v.clone()), Bound::Unbounded),
            CmpOp::Ge => (Bound::Included(v.clone()), Bound::Unbounded),
            CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(v.clone())),
            CmpOp::Le => (Bound::Unbounded, Bound::Included(v.clone())),
            CmpOp::Eq | CmpOp::Ne => return true,
        };
        lower = crate::facets::support::tighter(lower.clone(), l, true);
        upper = crate::facets::support::tighter(upper.clone(), u, false);
        false
    });
    (lower, upper)
}

/// The columns ranged by `<`, `<=`, `>`, `>=` in `rest` (not `Float64`, a value of the
/// column's type), in order of first use.
pub(super) fn ranged_columns(def: &TableDef, rest: &[BoundExpr]) -> Vec<ColumnId> {
    let mut ranged: Vec<ColumnId> = Vec::new();
    for e in rest {
        if let Some((c, op, v)) = e.as_column_cmp()
            && matches!(op, CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge)
            && def.columns.get(c.index()).is_some_and(|d| {
                !matches!(
                    d.data_type,
                    rizzdb_core::DataType::Float32 | rizzdb_core::DataType::Float64
                ) && d.data_type.admits(v)
            })
            && !ranged.contains(&c)
        {
            ranged.push(c);
        }
    }
    ranged
}

/// How band `b` of `bands` (its values `[bounds[b−1], bounds[b])`, unbounded at the ends)
/// stands to the range `(lower, upper)`: `Some(true)` wholly inside, `Some(false)` partly
/// (an edge band), `None` outside. Decided on the bounds alone, so a band whose values all
/// lie in the range but not provably so is an edge band (its rows are checked).
pub(super) fn band_in_range(
    bands: &Bands,
    b: usize,
    lower: &std::ops::Bound<Value>,
    upper: &std::ops::Bound<Value>,
) -> Option<bool> {
    use std::ops::Bound;
    let bounds = bands.bounds();
    let lo = b.checked_sub(1).map(|i| &bounds[i]); // `None`: unbounded below
    let hi = bounds.get(b); // `None`: unbounded above
    // Outside: every value below the lower bound or above the upper one.
    let below = match (lower, hi) {
        (Bound::Included(l) | Bound::Excluded(l), Some(h)) => h <= l,
        _ => false,
    };
    let above = match (upper, lo) {
        (Bound::Included(u), Some(lo)) => lo > u,
        (Bound::Excluded(u), Some(lo)) => lo >= u,
        _ => false,
    };
    if below || above {
        return None;
    }
    let from_lower = match (lower, lo) {
        (Bound::Unbounded, _) => true,
        (Bound::Included(l), Some(lo)) => lo >= l,
        (Bound::Excluded(l), Some(lo)) => lo > l,
        (_, None) => false,
    };
    let to_upper = match (upper, hi) {
        (Bound::Unbounded, _) => true,
        // Every value `< h ≤ u` is in the range.
        (Bound::Included(u) | Bound::Excluded(u), Some(h)) => h <= u,
        (_, None) => false,
    };
    Some(from_lower && to_upper)
}

/// ADR-0044: the range conjuncts of `rest` on a column that a banded bitmap position holds,
/// taken out of `rest`: per column, a condition on the bands the range touches (exact as a
/// bitmap condition: the engine rechecks rows changed since its capture), and the rows of its
/// edge bands (partly in the range) that the request's exact conditions `exact` keep and whose
/// value lies outside the range, returned to be left out of the request: the edge rows less an
/// ordered index's entries in the edge bands' parts of the range when an index leading with
/// the column is readable, else read by row. A column stays in `rest` (for the ordered index or the scan)
/// when the engine gives no set of the edge bands' rows (this transaction's own writes, an
/// index not covering the snapshot), when those rows are more than half the table's (reading
/// them would cost more than a scan of the column), or when the range touches no band.
pub(super) fn banded_ranges(
    reader: &impl Reader,
    def: &TableDef,
    indexes: &[IndexDef],
    exact: &[BitmapCond],
    taken: &BTreeSet<ColumnId>,
    rest: &mut Vec<BoundExpr>,
) -> Result<(Vec<BitmapCond>, Option<Candidates>)> {
    let st = reader.statement();
    let mut conds = Vec::new();
    let mut out: Option<Candidates> = None;
    for c in ranged_columns(def, rest) {
        if taken.contains(&c) {
            continue;
        }
        let Some((index, position)) = position_on(indexes, c, true) else {
            continue;
        };
        let bands = index.bitmap_positions()[usize::from(position)]
            .bands
            .clone()
            .expect("a banded position");
        let mut trial = rest.clone();
        let (lower, upper) = take_range(&mut trial, c, def.columns[c.index()].data_type);
        let (mut touched, mut edges, mut edge_bands) = (Vec::new(), Vec::new(), Vec::new());
        for b in 0..=bands.len() {
            if let Some(inside) = band_in_range(&bands, b, &lower, &upper) {
                let v = Value::Int64(i64::try_from(b).expect("at most 255 bands"));
                if !inside {
                    edges.push(v.clone());
                    edge_bands.push(b);
                }
                touched.push(v);
            }
        }
        if touched.is_empty() {
            continue;
        }
        let mut outside = Candidates::new();
        if !edges.is_empty() {
            let request = FacetRequest {
                table: def.id,
                rows: None,
                rows_not: None,
                // Only the edge rows the request's exact conditions keep (on other columns:
                // `taken`) can match it: the rest are not read.
                filters: std::iter::once(FacetSelect::new(index.id, position, edges))
                    .chain(
                        exact
                            .iter()
                            .map(|e| FacetSelect::new(e.index.id, e.position, e.values.clone())),
                    )
                    .collect(),
                selections: Vec::new(),
                counts: vec![IndexColumn::new(index.id, position)],
            };
            let edge_rows = match reader.try_facet_matched_rows(&request) {
                Ok(Some(rows)) => rows,
                Ok(None) | Err(Error::NotCovered { .. }) => continue,
                Err(e) => return Err(e),
            };
            let table_rows = reader.table_rows_estimate(def.id).unwrap_or(u64::MAX);
            if edge_rows.len().saturating_mul(2) > table_rows {
                continue;
            }
            let ordered = indexes.iter().find(|i| {
                i.is_ordered()
                    && i.ordered_columns().first() == Some(&c)
                    && reader.index_readable(i.id)
            });
            outside = match ordered {
                // The edge rows in the range are an ordered index's entries in each edge band's
                // part of the range (contiguous entries, no row read); the rest are outside.
                Some(ordered) => {
                    let index_cols = ordered.ordered_index_columns(def);
                    let bounds = bands.bounds();
                    let mut inside = Candidates::new();
                    for &b in &edge_bands {
                        use std::ops::Bound;
                        let lo = b
                            .checked_sub(1)
                            .map_or(Bound::Unbounded, |i| Bound::Included(bounds[i].clone()));
                        let hi = bounds
                            .get(b)
                            .map_or(Bound::Unbounded, |h| Bound::Excluded(h.clone()));
                        let range = rizzdb_core::KeyRange::index(
                            &index_cols,
                            &[],
                            crate::facets::support::tighter(lower.clone(), lo, true).as_ref(),
                            crate::facets::support::tighter(upper.clone(), hi, false).as_ref(),
                        )?;
                        st.check_cancel()?;
                        let mut range_guard = crate::budget::BudgetGuard::new(&st);
                        if st.get().metered() {
                            let est = reader.index_range_count(ordered.id, &range)?;
                            let est_bytes = usize::try_from(est)
                                .unwrap_or(usize::MAX)
                                .saturating_mul(std::mem::size_of::<RowId>());
                            range_guard.reserve(est_bytes)?;
                        }
                        // whole-read: the facet's candidate ids, reserved in the pool from the range's count first.
                        let batch = reader.index_range_keep_columns(
                            def.id,
                            ordered.id,
                            &range,
                            &rizzdb_txn::IndexKeep::All,
                            &[],
                        )?;
                        if st.get().metered() {
                            let actual = crate::budget::batch_bytes(&batch);
                            if actual > range_guard.reserved() {
                                range_guard.reserve(actual - range_guard.reserved())?;
                            }
                        }
                        inside = inside.or(&Candidates::from_sorted(
                            batch.row_ids.iter().map(|id| id.sequence),
                        ));
                    }
                    edge_rows.and_not(&inside)
                }
                None => {
                    let range = rizzdb_core::ValueRange {
                        column: c,
                        lower: lower.clone(),
                        upper: upper.clone(),
                    };
                    let metered = st.get().metered();
                    let mut seqs_guard = crate::budget::BudgetGuard::new(&st);
                    let mut seqs: Vec<u64> = Vec::new();
                    let mut chunk = Vec::with_capacity(4_096);
                    let mut iter = edge_rows.iter().map(RowId::new);
                    loop {
                        chunk.clear();
                        chunk.extend(iter.by_ref().take(4_096));
                        if chunk.is_empty() {
                            break;
                        }
                        st.check_cancel()?;
                        // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
                        let batch = reader.fetch_rows_columns(def.id, &chunk, &[c])?;
                        let mut chunk_guard = crate::budget::BudgetGuard::new(&st);
                        if metered {
                            chunk_guard.reserve(crate::budget::batch_bytes(&batch))?;
                        }
                        let column = &batch.columns[0];
                        let before = seqs.len();
                        for (r, row_id) in batch.row_ids.iter().enumerate() {
                            if !range.matches(&column.get(r)) {
                                seqs.push(row_id.sequence);
                            }
                        }
                        if metered {
                            let added = seqs.len() - before;
                            seqs_guard.reserve(added.saturating_mul(std::mem::size_of::<u64>()))?;
                        }
                    }
                    Candidates::from_sorted(seqs)
                }
            };
        }
        *rest = trial;
        conds.push(BitmapCond {
            index: index.clone(),
            position,
            values: touched,
        });
        out = Some(match out.take() {
            Some(prev) => prev.or(&outside),
            None => outside,
        });
    }
    Ok((conds, out))
}

/// Range conjuncts as row sets. [`ordered_ranges`]' answer: the rows meeting
/// them (`rows`, intersected), and the rows of a non-nullable column outside its range when
/// those are fewer (`rows_not`, united: the request leaves them out of the visible rows).
#[derive(Default)]
pub(super) struct RangeRows {
    rows: Option<Candidates>,
    rows_not: Option<Candidates>,
}

/// The range conjuncts of `rest` that a readable ordered index answers
/// exactly, taken out of `rest`. A column ranged by `<`, `<=`, `>`, `>=` (not `Float64`) is
/// answered by the ordered index whose columns are an equality prefix (single-value equalities
/// of `conds`) followed by it, the longest prefix first: the index entries in the range, read
/// without their rows (an empty projection), with the transaction's own writes. NULLs meet no
/// range, and `KeyRange::index` excludes them. For a non-nullable column whose range holds more
/// than half of the prefix's entries (storage estimates), the entries outside it are read
/// instead and left out (every row of the prefix has one entry).
pub(super) fn ordered_ranges(
    reader: &impl Reader,
    def: &TableDef,
    indexes: &[IndexDef],
    conds: &[BitmapCond],
    rest: &mut Vec<BoundExpr>,
) -> Result<RangeRows> {
    let st = reader.statement();
    use std::ops::Bound;
    let eq_of = |c: ColumnId| {
        conds.iter().find_map(|cond| match cond.values.as_slice() {
            [v] if cond.column() == c && !cond.banded() => Some(v.clone()),
            _ => None,
        })
    };
    let ranged = ranged_columns(def, rest);
    let read = |index: &IndexDef, range: &rizzdb_core::KeyRange| -> Result<Candidates> {
        st.check_cancel()?;
        let mut range_guard = crate::budget::BudgetGuard::new(&st);
        if st.get().metered() {
            let est = reader.index_range_count(index.id, range)?;
            let est_bytes = usize::try_from(est)
                .unwrap_or(usize::MAX)
                .saturating_mul(std::mem::size_of::<RowId>());
            range_guard.reserve(est_bytes)?;
        }
        // whole-read: the facet's candidate ids, reserved in the pool from the range's count first.
        let batch = reader.index_range_keep_columns(
            def.id,
            index.id,
            range,
            &rizzdb_txn::IndexKeep::All,
            &[],
        )?;
        if st.get().metered() {
            let actual = crate::budget::batch_bytes(&batch);
            if actual > range_guard.reserved() {
                range_guard.reserve(actual - range_guard.reserved())?;
            }
        }
        Ok(profile::timed(Phase::SetBuild, || {
            Candidates::from_sorted(batch.row_ids.iter().map(|id| id.sequence))
        }))
    };
    let flip = |b: &Bound<Value>| match b {
        Bound::Included(v) => Bound::Excluded(v.clone()),
        Bound::Excluded(v) => Bound::Included(v.clone()),
        Bound::Unbounded => Bound::Unbounded,
    };
    let mut out = RangeRows::default();
    for c in ranged {
        // The index with the longest equality prefix before `c`, then the lowest id.
        let best = indexes
            .iter()
            .filter(|i| i.is_ordered() && reader.index_readable(i.id))
            .filter_map(|i| {
                let cols = i.ordered_columns();
                let at = cols.iter().position(|x| *x == c)?;
                let eq = cols[..at]
                    .iter()
                    .map(|x| eq_of(*x))
                    .collect::<Option<Vec<_>>>()?;
                Some((std::cmp::Reverse(eq.len()), i.id.get(), i, eq))
            })
            .min_by_key(|(len, id, ..)| (*len, *id));
        let Some((_, _, index, eq)) = best else {
            continue;
        };
        let (lower, upper) = take_range(rest, c, def.columns[c.index()].data_type);
        let index_cols = index.ordered_index_columns(def);
        let range = rizzdb_core::KeyRange::index(&index_cols, &eq, lower.as_ref(), upper.as_ref())?;
        let prefix = if eq.is_empty() {
            rizzdb_core::KeyRange::all()
        } else {
            rizzdb_core::KeyRange::index_prefix(&index_cols, &eq)?
        };
        // A wide range of a column table is read from the column (one filtered scan, ~0.03 µs a
        // row) rather than from the index (an entry and its row's visibility, ~0.3 µs): past an
        // eighth of the table in entries.
        let entries = match (
            reader.ordered_range_estimate(index.id, &range),
            reader.ordered_range_estimate(index.id, &prefix),
        ) {
            (Some(inside), Some(all)) if !def.columns[c.index()].nullable => {
                Some(inside.min(all.saturating_sub(inside)))
            }
            (inside, _) => inside,
        };
        if def.storage == TableStorage::Column
            && let (Some(entries), Some(rows)) = (entries, reader.table_rows_estimate(def.id))
            && entries.saturating_mul(8) > rows
        {
            let filter = rizzdb_core::ValueRange {
                column: c,
                lower: lower.clone(),
                upper: upper.clone(),
            };
            let columns: [ColumnId; 0] = [];
            let mut seqs: Vec<u64> = Vec::new();
            let mut seqs_guard = crate::budget::BudgetGuard::new(&st);
            let metered = st.get().metered();
            for batch in reader.table_columns(def.id, &columns, std::slice::from_ref(&filter))? {
                let batch = batch?;
                st.check_cancel()?;
                if metered {
                    seqs_guard.reserve(
                        batch
                            .row_ids
                            .len()
                            .saturating_mul(std::mem::size_of::<u64>()),
                    )?;
                }
                seqs.extend(batch.row_ids.iter().map(|id| id.sequence));
                st.check_cancel()?;
            }
            let set = profile::timed(Phase::SetBuild, || Candidates::from_sorted(seqs));
            out.rows = Some(match out.rows.take() {
                Some(prev) => prev.and(&set),
                None => set,
            });
            continue;
        }
        let outside_fewer = !def.columns[c.index()].nullable
            && match (
                reader.ordered_range_estimate(index.id, &range),
                reader.ordered_range_estimate(index.id, &prefix),
            ) {
                (Some(inside), Some(all)) => inside.saturating_mul(2) > all,
                _ => false,
            };
        if outside_fewer {
            let mut not = Candidates::new();
            if !matches!(lower, Bound::Unbounded) {
                let below = rizzdb_core::KeyRange::index(
                    &index_cols,
                    &eq,
                    Bound::Unbounded,
                    flip(&lower).as_ref(),
                )?;
                not = not.or(&read(index, &below)?);
            }
            if !matches!(upper, Bound::Unbounded) {
                let above = rizzdb_core::KeyRange::index(
                    &index_cols,
                    &eq,
                    flip(&upper).as_ref(),
                    Bound::Unbounded,
                )?;
                not = not.or(&read(index, &above)?);
            }
            out.rows_not = Some(match out.rows_not.take() {
                Some(prev) => prev.or(&not),
                None => not,
            });
        } else {
            let set = read(index, &range)?;
            out.rows = Some(match out.rows.take() {
                Some(prev) => prev.and(&set),
                None => set,
            });
        }
    }
    Ok(out)
}
