//! Bitmap, fetch, and scan facet count execution (`ADR-0032`).

use std::collections::BTreeMap;
use std::ops::Bound;

use rizzdb_core::profile::{self, Phase};
use rizzdb_core::{
    Batch, ColumnId, DataType, Error, Result, RowId, TableStorage, Value, ValueRange,
    coerce_shredded_scalar, json_extract_normalized_scalar, json_extract_normalized_typed,
};
use rizzdb_txn::{Candidates, FacetCounts, FacetRequest, JsonBitmapPred};

use crate::kernels::Layout;
use crate::reader::Reader;

use super::plan::plan_facets;
use super::{FacetPath, FacetPlan, FacetQuery};

pub(super) fn match_json_row_values(val: &Value, path: &str, values: &[Value]) -> bool {
    let Value::Json(j) = val else {
        return false;
    };
    if let Ok(Some(sv)) = json_extract_normalized_scalar(j, path) {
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
        json_extract_normalized_typed(j, path, dt).ok().as_ref() == Some(target)
    })
}

pub(super) fn match_json_row_range(
    val: &Value,
    path: &str,
    target_type: DataType,
    range: &ValueRange,
) -> bool {
    let Value::Json(j) = val else {
        return false;
    };
    let Ok(extracted) = json_extract_normalized_typed(j, path, target_type) else {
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

/// Evaluates all JSON range + selection predicates on `plan` via live `JsonBitmap` indexes,
/// returning per-column `Candidates` and their intersection.
pub(super) fn eval_json_by_col(
    reader: &impl Reader,
    plan: &FacetPlan,
    include_selections: bool,
) -> Result<BTreeMap<ColumnId, Candidates>> {
    let mut by_col: BTreeMap<ColumnId, Vec<JsonBitmapPred<'_>>> = BTreeMap::new();
    for (c, path, ty, range) in &plan.json_ranges {
        by_col.entry(*c).or_default().push(JsonBitmapPred::Range {
            path,
            target_type: *ty,
            range,
        });
    }
    if include_selections {
        for (c, path, values) in &plan.json_selections {
            by_col
                .entry(*c)
                .or_default()
                .push(JsonBitmapPred::Values { path, values });
        }
    }
    let mut out = BTreeMap::new();
    for (c, preds) in by_col {
        let idx = *plan
            .json_indexes
            .get(&c)
            .expect("json_indexed checked before calling eval_json_by_col");
        let set = reader.json_bitmap_eval(idx, &preds)?;
        out.insert(c, set);
    }
    Ok(out)
}

pub(super) fn intersect_candidates(
    a: Option<Candidates>,
    b: Option<Candidates>,
) -> Option<Candidates> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.and(&y)),
        (x, y) => x.or(y),
    }
}

/// Executes `FacetPath::Bitmap` when `plan.has_json_facets()` is true (`ADR-0049`).
pub(super) fn bitmap_json_counts(reader: &impl Reader, plan: &FacetPlan) -> Result<FacetCounts> {
    let st = reader.statement();
    let json_by_col = eval_json_by_col(reader, plan, true)?;
    let mut json_all: Option<Candidates> = None;
    for set in json_by_col.values() {
        json_all = Some(match json_all {
            Some(prev) => prev.and(set),
            None => set.clone(),
        });
    }

    // 1. Scalar facet counts + `matched` (when scalar request is present).
    let mut result = if let Some(req) = &plan.request {
        let mut scalar_req = req.clone();
        scalar_req.rows = intersect_candidates(scalar_req.rows, json_all.clone());
        if plan.forced {
            reader.facet_counts_filtered(&scalar_req)?
        } else {
            reader.try_facet_counts_filtered(&scalar_req)?
        }
    } else {
        FacetCounts {
            matched: 0,
            columns: Vec::new(),
            json_columns: Vec::new(),
            bands: Vec::new(),
            rows_fetched: 0,
        }
    };

    // 2. Disjunctive JSON path counts (and `matched` when there was no scalar request).
    if plan.json_counts.is_empty() {
        if plan.request.is_none() {
            // Pure JSON filter/selection query with no counts: compute exact `matched`.
            let combined = intersect_candidates(plan.rows.clone(), json_all);
            result.matched = match (combined, &plan.rows_not) {
                (Some(c), Some(not)) => {
                    let c = c.and_not(not);
                    usize::try_from(c.len()).unwrap_or(usize::MAX)
                }
                (Some(c), None) => usize::try_from(c.len()).unwrap_or(usize::MAX),
                (None, _) => {
                    // Only possible if a JSON column was referenced without ranges/selections/counts.
                    0
                }
            };
        }
        return Ok(result);
    }

    // Compute exact scalar base rows (all scalar filters + ALL scalar selections + FTS/ordered ranges).
    let (scalar_base, scalar_base_not) = if plan.conds.is_empty() && plan.selections.is_empty() {
        (plan.rows.clone(), plan.rows_not.clone())
    } else {
        let req = plan
            .request
            .as_ref()
            .expect("scalar conditions imply a scalar request");
        let base_req = FacetRequest {
            table: plan.table,
            rows: plan.rows.clone(),
            rows_not: plan.rows_not.clone(),
            filters: req.filters.clone(),
            selections: req.selections.clone(),
            counts: Vec::new(),
        };
        match reader.try_facet_matched_rows(&base_req)? {
            Some(rows) => (Some(rows), None),
            None => {
                // Transaction has uncommitted writes on the table: stream exact counts from
                // scalar candidates overlaid with own writes in bounded chunks.
                if let Some(ids) = reader.facet_candidate_ids(req, plan.forced)? {
                    let metered = st.get().metered();
                    let mut ids_guard = crate::budget::BudgetGuard::new(&st);
                    if metered {
                        ids_guard
                            .reserve(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                    }
                    let mut counter = Counter::new(plan, reader.statement());
                    for chunk in ids.chunks(4_096) {
                        st.check_cancel()?;
                        // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
                        let batch = reader.fetch_rows_columns(plan.table, chunk, &plan.needed)?;
                        let mut batch_guard = crate::budget::BudgetGuard::new(&st);
                        if metered {
                            batch_guard.reserve(crate::budget::batch_bytes(&batch))?;
                        }
                        counter.fold(&batch)?;
                    }
                    return Ok(counter.finish());
                }
                let batch = if plan.forced {
                    reader.facet_candidates(req, &plan.needed)?
                } else {
                    reader.try_facet_candidates(req, &plan.needed)?
                };
                crate::budget::charge_batch(st.get(), &batch);
                st.check_cancel()?;
                return fetch_counts(reader, plan, &batch);
            }
        }
    };

    // Group counted JSON paths by JSON column while preserving original output order.
    let mut counts_by_col: BTreeMap<ColumnId, Vec<(usize, String)>> = BTreeMap::new();
    for (idx, (c, path)) in plan.json_counts.iter().enumerate() {
        counts_by_col
            .entry(*c)
            .or_default()
            .push((idx, path.clone()));
    }

    let mut json_columns = vec![Vec::new(); plan.json_counts.len()];
    let mut single_col_matched: Option<usize> = None;
    for (col, entries) in &counts_by_col {
        let idx = *plan
            .json_indexes
            .get(col)
            .expect("json_indexed checked before calling bitmap_json_counts");
        let mut col_base = scalar_base.clone();
        for (other_col, other_set) in &json_by_col {
            if other_col != col {
                col_base = intersect_candidates(col_base, Some(other_set.clone()));
            }
        }
        let col_ranges: Vec<(String, DataType, ValueRange)> = plan
            .json_ranges
            .iter()
            .filter(|(c, ..)| c == col)
            .map(|(_, p, ty, r)| (p.clone(), *ty, r.clone()))
            .collect();
        let col_sels: Vec<(String, Vec<Value>)> = plan
            .json_selections
            .iter()
            .filter(|(c, ..)| c == col)
            .map(|(_, p, vs)| (p.clone(), vs.clone()))
            .collect();
        let col_paths: Vec<String> = entries.iter().map(|(_, p)| p.clone()).collect();
        let jres = reader.json_bitmap_facet_counts(
            idx,
            col_base.as_ref(),
            scalar_base_not.as_ref(),
            &col_ranges,
            &col_sels,
            &col_paths,
        )?;
        result.rows_fetched += jres.rows_fetched;
        if counts_by_col.len() == 1 {
            single_col_matched = Some(jres.matched);
        }
        for ((out_idx, _), vals) in entries.iter().zip(jres.columns) {
            json_columns[*out_idx] = vals;
        }
    }
    result.json_columns = json_columns;
    if plan.request.is_none() {
        if let Some(m) = single_col_matched {
            result.matched = m;
        } else {
            let mut set = match intersect_candidates(scalar_base, json_all) {
                Some(c) => c,
                None => {
                    let first_idx = *plan.json_indexes.values().next().expect("at least one");
                    reader.json_bitmap_eval(first_idx, &[])?
                }
            };
            if let Some(not) = &scalar_base_not {
                set = set.and_not(not);
            }
            result.matched = usize::try_from(set.len()).unwrap_or(usize::MAX);
        }
    }
    Ok(result)
}

/// The counts of the `Fetch` and `Scan` paths, folded batch by batch.
struct Counter<'p> {
    plan: &'p FacetPlan,
    st: rizzdb_core::ctx::SharedResources,
    matched: usize,
    columns: Vec<BTreeMap<Value, usize>>,
    json_columns: Vec<BTreeMap<Value, usize>>,
    rows: usize,
}

impl<'p> Counter<'p> {
    fn new(plan: &'p FacetPlan, st: rizzdb_core::ctx::SharedResources) -> Self {
        Self {
            plan,
            st,
            matched: 0,
            columns: vec![BTreeMap::new(); plan.counts.len()],
            json_columns: vec![BTreeMap::new(); plan.json_counts.len()],
            rows: 0,
        }
    }

    /// Folds a batch of `plan.needed`: the rows where the whole filter is `TRUE`, each counted
    /// in every column whose filters and other selections it meets (disjunctive).
    fn fold(&mut self, batch: &Batch) -> Result<()> {
        self.st.check_cancel()?;
        let plan = self.plan;
        self.rows += batch.len();
        let layout = Layout(&plan.needed);
        let mut rows = rizzdb_exec::kernels::select(plan.filter.as_ref(), batch, &layout)?;
        if let Some(set) = &plan.rows {
            rows.retain(|&r| set.contains(batch.row_ids[r].sequence));
        }
        if let Some(not) = &plan.rows_not {
            rows.retain(|&r| !not.contains(batch.row_ids[r].sequence));
        }
        if !plan.json_ranges.is_empty() {
            rows.retain(|&r| {
                plan.json_ranges.iter().all(|(c, path, ty, range)| {
                    let val = layout.column(batch, *c).get(r);
                    match_json_row_range(&val, path, *ty, range)
                })
            });
        }
        let selected: Vec<_> = plan
            .selections
            .iter()
            .map(|(c, values)| (*c, values, layout.column(batch, *c)))
            .collect();
        let counted: Vec<_> = plan
            .counts
            .iter()
            .map(|c| (*c, layout.column(batch, *c)))
            .collect();
        let json_selected: Vec<_> = plan
            .json_selections
            .iter()
            .map(|(c, path, values)| (*c, path.as_str(), values, layout.column(batch, *c)))
            .collect();
        let json_counted: Vec<_> = plan
            .json_counts
            .iter()
            .map(|(c, path)| (*c, path.as_str(), layout.column(batch, *c)))
            .collect();
        let mut meets = vec![false; selected.len()];
        let mut json_meets = vec![false; json_selected.len()];
        let metered = self.st.get().metered();
        // A column addressed by band is compared and counted by its band.
        for (idx, r) in rows.into_iter().enumerate() {
            if idx & 0xff == 0 {
                self.st.check_cancel()?;
            }
            for (m, (c, values, column)) in meets.iter_mut().zip(&selected) {
                *m = values.contains(&plan.code(*c, column.get(r)));
            }
            for (m, (_, path, values, column)) in json_meets.iter_mut().zip(&json_selected) {
                *m = match_json_row_values(&column.get(r), path, values);
            }
            let all_scalar = meets.iter().all(|m| *m);
            let all_json = json_meets.iter().all(|m| *m);
            if all_scalar && all_json {
                self.matched += 1;
            }
            if all_json {
                for (counts, (c, column)) in self.columns.iter_mut().zip(&counted) {
                    let meets_others = selected.iter().zip(&meets).all(|((s, ..), m)| *m || s == c);
                    if meets_others {
                        let key = plan.code(*c, column.get(r));
                        if let Some(cnt) = counts.get_mut(&key) {
                            *cnt += 1;
                        } else {
                            if metered {
                                self.st
                                    .get()
                                    .reserve(crate::budget::value_bytes(&key).saturating_add(64))?;
                            }
                            counts.insert(key, 1);
                        }
                    }
                }
            }
            if all_scalar {
                for (counts, (c, path, column)) in self.json_columns.iter_mut().zip(&json_counted) {
                    let meets_others = json_selected
                        .iter()
                        .zip(&json_meets)
                        .all(|((sc, sp, ..), m)| *m || (sc == c && sp == path));
                    if meets_others
                        && let Value::Json(j) = column.get(r)
                        && let Ok(Some(sv)) = json_extract_normalized_scalar(&j, path)
                    {
                        if let Some(cnt) = counts.get_mut(&sv) {
                            *cnt += 1;
                        } else {
                            if metered {
                                self.st
                                    .get()
                                    .reserve(crate::budget::value_bytes(&sv).saturating_add(64))?;
                            }
                            counts.insert(sv, 1);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> FacetCounts {
        FacetCounts {
            matched: self.matched,
            columns: self
                .columns
                .into_iter()
                .map(|c| c.into_iter().collect())
                .collect(),
            json_columns: self
                .json_columns
                .into_iter()
                .map(|c| c.into_iter().collect())
                .collect(),
            rows_fetched: self.rows,
            bands: self
                .plan
                .counts
                .iter()
                .map(|c| self.plan.bands(*c).cloned())
                .collect(),
        }
    }
}

pub(super) fn scan_counts(reader: &impl Reader, plan: &FacetPlan) -> Result<FacetCounts> {
    let mut counter = Counter::new(plan, reader.statement());
    let stream = if plan.def.storage != TableStorage::Reference {
        reader.table_columns(plan.table, &plan.needed, &[])?
    } else {
        reader.rows(plan.table, &plan.needed)?
    };
    let _t = profile::timer(Phase::FacetCount);
    for batch in stream {
        counter.fold(&batch?)?;
    }
    Ok(counter.finish())
}

pub(super) fn fetch_counts(
    reader: &impl Reader,
    plan: &FacetPlan,
    batch: &Batch,
) -> Result<FacetCounts> {
    let _t = profile::timer(Phase::FacetCount);
    let mut counter = Counter::new(plan, reader.statement());
    counter.fold(batch)?;
    Ok(counter.finish())
}

/// Answers a facet query (module docs): the counts and the path that answered them.
///
/// `FacetCounts::rows_fetched` is the engine's `|R − W|` on the `Bitmap` path, and the rows the
/// path read and evaluated on `Fetch` (the candidates) and `Scan` (every visible row).
///
/// # Errors
///
/// `UnknownColumnName` and the binding errors of the filter; `InvalidQuery` for a selection
/// value its column's type does not admit (for a column addressed by band: a band number
/// outside `0..=len`), a band selection or count on a column no index position bands (on every
/// path), two selections on one column, a forced `Bitmap` or
/// `Fetch` with a selection or counted column without a bitmap index, a forced `Bitmap` with
/// a filter conjunct no bitmap index answers, and the engine's request checks; on a forced
/// path, `NotCovered` after the engine's wait; the reads' errors.
pub fn facets(reader: &impl Reader, q: &FacetQuery) -> Result<(FacetCounts, FacetPath)> {
    let (counts, path) = facets_on_path(reader, q)?;
    profile::count(profile::Counter::FacetCandidates, counts.matched as u64);
    profile::count(
        profile::Counter::FacetValues,
        counts.columns.iter().map(|c| c.len() as u64).sum::<u64>()
            + counts
                .json_columns
                .iter()
                .map(|c| c.len() as u64)
                .sum::<u64>(),
    );
    Ok((counts, path))
}

pub(super) fn facets_on_path(
    reader: &impl Reader,
    q: &FacetQuery,
) -> Result<(FacetCounts, FacetPath)> {
    let st = reader.statement();
    let plan = profile::timed(Phase::Plan, || plan_facets(reader, q))?;
    let request = plan.request.as_ref();
    let not_covered = |e: &Error| matches!(e, Error::NotCovered { .. });
    match plan.path {
        FacetPath::Bitmap => {
            let counts = if plan.has_json_facets() {
                bitmap_json_counts(reader, &plan)
            } else {
                let r = request.expect("a request");
                if plan.forced {
                    reader.facet_counts_filtered(r)
                } else {
                    reader.try_facet_counts_filtered(r)
                }
            };
            match counts {
                Err(e) if !plan.forced && not_covered(&e) => {
                    Ok((scan_counts(reader, &plan)?, FacetPath::Scan))
                }
                counts => Ok((counts?, FacetPath::Bitmap)),
            }
        }
        FacetPath::Fetch => {
            let batch = if let Some(r) = request {
                // On Fetch, restrict candidates by JSON ranges (which apply to every count),
                // leaving JSON selections for disjunctive evaluation in `Counter::fold`.
                let mut fetch_req = r.clone();
                if plan.has_json_facets() && plan.json_indexed && !plan.json_ranges.is_empty() {
                    match eval_json_by_col(reader, &plan, false) {
                        Ok(by_col) => {
                            for set in by_col.values() {
                                fetch_req.rows =
                                    intersect_candidates(fetch_req.rows, Some(set.clone()));
                            }
                        }
                        Err(e) if !plan.forced && not_covered(&e) => {
                            return Ok((scan_counts(reader, &plan)?, FacetPath::Scan));
                        }
                        Err(e) => return Err(e),
                    }
                }
                let ids_opt = match reader.facet_candidate_ids(&fetch_req, plan.forced) {
                    Ok(opt) => opt,
                    Err(e) if !plan.forced && not_covered(&e) => {
                        return Ok((scan_counts(reader, &plan)?, FacetPath::Scan));
                    }
                    Err(e) => return Err(e),
                };
                if let Some(ids) = ids_opt {
                    let _t = profile::timer(Phase::FacetCount);
                    let metered = st.get().metered();
                    let mut ids_guard = crate::budget::BudgetGuard::new(&st);
                    if metered {
                        ids_guard
                            .reserve(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                    }
                    let mut counter = Counter::new(&plan, reader.statement());
                    for chunk in ids.chunks(4_096) {
                        st.check_cancel()?;
                        // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
                        let batch = match reader.fetch_rows_columns(plan.table, chunk, &plan.needed)
                        {
                            Ok(b) => b,
                            Err(e) if !plan.forced && not_covered(&e) => {
                                return Ok((scan_counts(reader, &plan)?, FacetPath::Scan));
                            }
                            Err(e) => return Err(e),
                        };
                        let mut batch_guard = crate::budget::BudgetGuard::new(&st);
                        if metered {
                            batch_guard.reserve(crate::budget::batch_bytes(&batch))?;
                        }
                        counter.fold(&batch)?;
                    }
                    return Ok((counter.finish(), FacetPath::Fetch));
                }
                if plan.forced {
                    reader.facet_candidates(&fetch_req, &plan.needed)
                } else {
                    reader.try_facet_candidates(&fetch_req, &plan.needed)
                }
            } else {
                // Pure JSON query on Fetch: fetch candidate rows matching JSON ranges (or all live
                // rows from the JSON bitmap when no range exists) and evaluate disjunctive counts.
                let cand = if !plan.json_ranges.is_empty() {
                    let by_col = match eval_json_by_col(reader, &plan, false) {
                        Ok(m) => m,
                        Err(e) if !plan.forced && not_covered(&e) => {
                            return Ok((scan_counts(reader, &plan)?, FacetPath::Scan));
                        }
                        Err(e) => return Err(e),
                    };
                    let mut acc = plan.rows.clone();
                    for set in by_col.values() {
                        acc = intersect_candidates(acc, Some(set.clone()));
                    }
                    acc
                } else if let Some(first_idx) = plan.json_indexes.values().next().copied() {
                    match reader.json_bitmap_eval(first_idx, &[]) {
                        Ok(live) => intersect_candidates(plan.rows.clone(), Some(live)),
                        Err(e) if !plan.forced && not_covered(&e) => {
                            return Ok((scan_counts(reader, &plan)?, FacetPath::Scan));
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    None
                };
                match cand {
                    Some(c) => {
                        let _t = profile::timer(Phase::FacetCount);
                        let mut counter = Counter::new(&plan, reader.statement());
                        let mut chunk = Vec::with_capacity(4_096);
                        let metered = st.get().metered();
                        let mut iter = c
                            .iter()
                            .filter(|&seq| {
                                plan.rows_not.as_ref().is_none_or(|not| !not.contains(seq))
                            })
                            .map(RowId::new);
                        loop {
                            chunk.clear();
                            chunk.extend(iter.by_ref().take(4_096));
                            if chunk.is_empty() {
                                break;
                            }
                            st.check_cancel()?;
                            let batch =
                                // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
                                match reader.fetch_rows_columns(plan.table, &chunk, &plan.needed) {
                                    Ok(b) => b,
                                    Err(e) if !plan.forced && not_covered(&e) => {
                                        return Ok((scan_counts(reader, &plan)?, FacetPath::Scan));
                                    }
                                    Err(e) => return Err(e),
                                };
                            let mut batch_guard = crate::budget::BudgetGuard::new(&st);
                            if metered {
                                batch_guard.reserve(crate::budget::batch_bytes(&batch))?;
                            }
                            counter.fold(&batch)?;
                        }
                        return Ok((counter.finish(), FacetPath::Fetch));
                    }
                    None => return Ok((scan_counts(reader, &plan)?, FacetPath::Scan)),
                }
            };
            match batch {
                Err(e) if !plan.forced && not_covered(&e) => {
                    Ok((scan_counts(reader, &plan)?, FacetPath::Scan))
                }
                batch => {
                    let batch = batch?;
                    crate::budget::charge_batch(st.get(), &batch);
                    st.check_cancel()?;
                    Ok((fetch_counts(reader, &plan, &batch)?, FacetPath::Fetch))
                }
            }
        }
        FacetPath::Scan => Ok((scan_counts(reader, &plan)?, FacetPath::Scan)),
    }
}
