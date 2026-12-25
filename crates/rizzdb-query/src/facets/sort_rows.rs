//! Facet row paging, sorted candidate walks, and keyset cursor execution (`ADR-0032`).

use std::collections::BTreeMap;

use rizzdb_core::profile::{self, Phase};
use rizzdb_core::{Batch, ColumnId, Error, Result, RowId, TableStorage, Value};
use rizzdb_txn::{Candidates, FacetRequest, FacetSelect, IndexColumn};

use crate::ResultSet;
use crate::facets::support::bitmap_index_on;
use crate::kernels::Layout;
use crate::reader::Reader;

use super::bitmap_exec::{
    eval_json_by_col, intersect_candidates, match_json_row_range, match_json_row_values,
};
use super::plan::plan_facets;
use super::{FacetPlan, FacetQuery};

/// The rows of a facet query, sorted and paged ([`facet_rows`]).
#[derive(Clone, Debug, PartialEq)]
pub struct FacetRows {
    /// Rows under the filter, every selection and the full-text match.
    pub total: usize,
    /// The page's rows, in order.
    pub row_ids: Vec<RowId>,
    /// The page's rows: the asked columns, in order.
    pub rows: ResultSet,
}

/// Returns the rows a facet query selects — its filter, every selection (its counts and
/// path are ignored) and its full-text match ([`FacetQuery::matching`]) — sorted by
/// `order_by` (then `RowId`; with an empty `order_by` and a full-text match, by BM25
/// relevance), skipping `offset` and keeping at most `limit`, with `columns`.
///
/// The candidates are the bitmap request's rows (`Txn::facet_candidates`: the conditions a
/// bitmap index answers and the full-text match), read with the conditions' and the sort's
/// columns and evaluated; without a bitmap index, or on `NotCovered`, the table's scan. The
/// page's `columns` are then read for its rows only.
///
/// # Errors
///
/// As [`super::facets`], and `UnknownColumnName` for an unknown asked or sort column.
pub fn facet_rows(
    reader: &impl Reader,
    q: &FacetQuery,
    columns: &[&str],
    order_by: &[(&str, crate::Order)],
    offset: usize,
    limit: usize,
) -> Result<FacetRows> {
    facet_rows_inner(reader, q, columns, order_by, None, offset, limit)
}

/// Like [`facet_rows`], starting strictly after the sort-key tuple `after` (keyset pagination,
/// no `OFFSET`).
///
/// `after` must be either empty (same as `offset = 0`) or have the same length and column types
/// as `order_by`. The returned `total` is still the total row count matching `q` (independent of
/// `after`), while `rows` and `row_ids` hold up to `limit` rows strictly after `after` in
/// `order_by` order.
///
/// # Errors
///
/// As [`facet_rows`], plus `ArityMismatch` if `after` is non-empty with length different from
/// `order_by`, or `TypeMismatch` if a cursor value does not match its sort column's type.
pub fn facet_rows_after(
    reader: &impl Reader,
    q: &FacetQuery,
    columns: &[&str],
    order_by: &[(&str, crate::Order)],
    after: &[Value],
    limit: usize,
) -> Result<FacetRows> {
    if after.is_empty() {
        return facet_rows_inner(reader, q, columns, order_by, None, 0, limit);
    }
    if after.len() != order_by.len() {
        return Err(Error::ArityMismatch {
            expected: order_by.len(),
            actual: after.len(),
        });
    }
    facet_rows_inner(reader, q, columns, order_by, Some(after), 0, limit)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn facet_rows_inner(
    reader: &impl Reader,
    q: &FacetQuery,
    columns: &[&str],
    order_by: &[(&str, crate::Order)],
    after: Option<&[Value]>,
    offset: usize,
    limit: usize,
) -> Result<FacetRows> {
    let st = reader.statement();
    let mut query = q.clone();
    query.counts.clear();
    query.json_counts.clear();
    query.force = None;
    let mut plan = profile::timed(Phase::Plan, || plan_facets(reader, &query))?;
    let mut json_applied_in_rows = !plan.has_json_facets();
    if plan.has_json_facets() && plan.json_indexed {
        match eval_json_by_col(reader, &plan, true) {
            Ok(by_col) => {
                for set in by_col.values() {
                    plan.rows = intersect_candidates(plan.rows.take(), Some(set.clone()));
                }
                if let Some(req) = &mut plan.request {
                    req.rows.clone_from(&plan.rows);
                }
                json_applied_in_rows = true;
            }
            Err(Error::NotCovered { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    let column = |name: &str| {
        plan.def
            .live_column_named(name)
            .ok_or_else(|| Error::UnknownColumnName {
                name: name.to_owned(),
            })
    };
    let out = columns
        .iter()
        .map(|c| column(c))
        .collect::<Result<Vec<_>>>()?;
    let keys = order_by
        .iter()
        .map(|(c, o)| Ok((column(c)?, *o)))
        .collect::<Result<Vec<_>>>()?;
    if let Some(cursor) = after {
        for (v, &(c, _)) in cursor.iter().zip(&keys) {
            let col_def = &plan.def.columns[c.index()];
            if matches!(v, Value::Null) {
                if !col_def.nullable {
                    return Err(Error::NullViolation { column: c });
                }
            } else if !col_def.data_type.admits(v) {
                return Err(Error::TypeMismatch { column: c });
            }
        }
    }
    let mut needed = plan.needed.clone();
    needed.extend(keys.iter().map(|(c, _)| *c));
    needed.sort_unstable();
    needed.dedup();
    let request = plan.request.clone().or_else(|| {
        let rows = plan.rows.clone()?;
        rows_request(reader, &plan, rows)
    });

    // Choose the lowest-memory collection strategy for the requested sort and page window:
    // - BM25 (full-text match with no explicit order_by): collect visible matching RowIds directly
    //   into a `Candidates` bitmap and call `fts_rank` (no sort, no Vec<Vec<Value>>, no throwaway
    //   Projection::Rows fetch).
    // - Bounded sorted page (`offset + limit <= TOP_K_LIMIT`): keep a bounded max-heap of size
    //   `offset + limit` (O(K) memory, O(N log K) time).
    // - Unbounded / deep sorted page: collect into a Vec while charging QueryMemoryPool
    //   incrementally per batch (including Value heap bytes).
    const FACET_TOP_K_MAX: usize = 4_096;
    let layout = Layout(&needed);
    let take_n = offset.saturating_add(limit);
    let mut total = 0usize;

    // When the engine request is the whole query, obtain its rows as a set (no row read), and
    // build the page from the set: BM25 within it, or the sort column's ordered index walked
    // within it, or the rows' sort columns alone.
    let whole = if json_applied_in_rows {
        match (&plan.request, &request) {
            (Some(r), _) if plan.residual.is_none() => Some(r),
            (None, Some(r)) if plan.filter.is_none() && plan.selections.is_empty() => Some(r),
            _ => None,
        }
    } else {
        None
    };
    let matched = match whole.map(|r| reader.try_facet_matched_rows(r)) {
        Some(Ok(set)) => set,
        Some(Err(Error::NotCovered { .. })) | None => None,
        Some(Err(e)) => return Err(e),
    };

    // Choosing the page is timed as `Sort` (the reads inside have their own phases).
    let sort_timer = profile::timer(Phase::Sort);
    let page: Vec<RowId> = if let Some(set) = &matched {
        total = usize::try_from(set.len()).unwrap_or(usize::MAX);
        let whole = whole.expect("the set's request");
        page_of_set(reader, q, &plan, whole, &keys, set, after, (offset, limit))?
    } else if let Some((index, text)) = &q.text
        && keys.is_empty()
    {
        let mut within = Candidates::new();
        for batch in candidate_batches(reader, &plan, request.as_ref(), &needed)? {
            let batch = batch?;
            for r in plan_select(&plan, &batch, &layout)? {
                total += 1;
                within.insert(batch.row_ids[r].sequence);
            }
            st.check_cancel()?;
        }
        if total == 0 || limit == 0 || offset >= total {
            Vec::new()
        } else {
            reader
                .fts_rank(index, text, Some(&within), take_n)?
                .into_iter()
                .skip(offset)
                .take(limit)
                .collect()
        }
    } else if take_n == 0 {
        for batch in candidate_batches(reader, &plan, request.as_ref(), &needed)? {
            let batch = batch?;
            total += plan_select(&plan, &batch, &layout)?.len();
            st.check_cancel()?;
        }
        Vec::new()
    } else if take_n <= FACET_TOP_K_MAX {
        let orders: std::sync::Arc<[crate::Order]> = keys.iter().map(|(_, o)| *o).collect();
        let mut heap: std::collections::BinaryHeap<FacetSortItem> =
            std::collections::BinaryHeap::with_capacity(take_n.min(256));
        let mut heap_guard = crate::budget::BudgetGuard::new(&st);
        let metered = st.get().metered();
        let item_bytes = |it: &FacetSortItem| -> usize {
            std::mem::size_of::<FacetSortItem>()
                + it.key.iter().map(crate::budget::value_bytes).sum::<usize>()
        };
        for batch in candidate_batches(reader, &plan, request.as_ref(), &needed)? {
            let batch = batch?;
            for r in plan_select(&plan, &batch, &layout)? {
                total += 1;
                let key: Vec<Value> = keys
                    .iter()
                    .map(|(c, _)| layout.column(&batch, *c).get(r))
                    .collect();
                if let Some(cursor) = after
                    && !is_strictly_after(&key, cursor, &keys)
                {
                    continue;
                }
                let cand = FacetSortItem {
                    key,
                    id: batch.row_ids[r],
                    orders: std::sync::Arc::clone(&orders),
                };
                if heap.len() < take_n {
                    if metered {
                        heap_guard.reserve(item_bytes(&cand))?;
                    }
                    heap.push(cand);
                } else if let Some(worst) = heap.peek()
                    && cand < *worst
                {
                    let new_b = if metered { item_bytes(&cand) } else { 0 };
                    let old_b = if metered { item_bytes(worst) } else { 0 };
                    if metered && new_b > old_b {
                        heap_guard.reserve(new_b - old_b)?;
                    }
                    let _ = heap.pop();
                    heap.push(cand);
                    if metered && old_b > new_b {
                        heap_guard.release(old_b - new_b);
                    }
                }
            }
            st.check_cancel()?;
        }
        heap.into_sorted_vec()
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|it| it.id)
            .collect()
    } else {
        let mut selected: Vec<(Vec<Value>, RowId)> = Vec::new();
        let metered = st.get().metered();
        for batch in candidate_batches(reader, &plan, request.as_ref(), &needed)? {
            let batch = batch?;
            let mut batch_bytes = 0usize;
            for r in plan_select(&plan, &batch, &layout)? {
                total += 1;
                let key: Vec<Value> = keys
                    .iter()
                    .map(|(c, _)| layout.column(&batch, *c).get(r))
                    .collect();
                if let Some(cursor) = after
                    && !is_strictly_after(&key, cursor, &keys)
                {
                    continue;
                }
                if metered {
                    batch_bytes += std::mem::size_of::<(Vec<Value>, RowId)>()
                        + key.iter().map(crate::budget::value_bytes).sum::<usize>();
                }
                selected.push((key, batch.row_ids[r]));
            }
            if metered && batch_bytes > 0 {
                st.get().reserve(batch_bytes)?;
            } else {
                st.check_cancel()?;
            }
        }
        selected.sort_by(|(a, ra), (b, rb)| cmp_sort_keys(a, *ra, b, *rb, &keys));
        selected
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(_, id)| id)
            .collect()
    };
    if matched.is_none() {
        profile::count(profile::Counter::SortRows, total as u64);
    }
    drop(sort_timer);

    // The page's columns, read directly for its rows only (no bitmap index required, never a
    // full-table scan fallback).
    let schema: Vec<(String, rizzdb_core::DataType)> = out
        .iter()
        .map(|c| {
            let col = &plan.def.columns[c.index()];
            (col.name.clone(), col.data_type)
        })
        .collect();
    let mut cols: Vec<rizzdb_core::Column> = schema
        .iter()
        .map(|(_, t)| rizzdb_core::Column::with_capacity(*t, page.len().min(4_096)))
        .collect();
    if !page.is_empty() && !out.is_empty() {
        let mut fetched_cols = out.clone();
        fetched_cols.sort_unstable();
        fetched_cols.dedup();
        let fetched_layout = Layout(&fetched_cols);
        let metered = st.get().metered();
        let mut out_guard = crate::budget::BudgetGuard::new(&st);
        for chunk in page.chunks(4_096) {
            st.check_cancel()?;
            // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
            let fetched = reader.fetch_rows_columns(plan.table, chunk, &fetched_cols)?;
            let mut chunk_guard = crate::budget::BudgetGuard::new(&st);
            if metered {
                chunk_guard.reserve(crate::budget::batch_bytes(&fetched))?;
            }
            let mut by_id: BTreeMap<RowId, usize> = BTreeMap::new();
            for (r, id) in fetched.row_ids.iter().enumerate() {
                by_id.insert(*id, r);
            }
            let before_rows = cols.first().map_or(0, |c| c.len());
            for id in chunk {
                let Some(&r) = by_id.get(id) else {
                    continue;
                };
                for (dst, c) in cols.iter_mut().zip(&out) {
                    dst.push_from(fetched_layout.column(&fetched, *c), r);
                }
            }
            if metered {
                let appended = cols.first().map_or(0, |c| c.len()) - before_rows;
                if appended > 0 {
                    let mut added_bytes = 0usize;
                    for c in &cols {
                        for idx in before_rows..(before_rows + appended) {
                            added_bytes =
                                added_bytes.saturating_add(crate::budget::value_bytes(&c.get(idx)));
                        }
                    }
                    out_guard.reserve(added_bytes)?;
                }
            }
        }
        // Release transient guard before permanent charge so output bytes are not double-counted.
        if metered {
            let final_rows = cols.first().map_or(0, |c| c.len());
            drop(out_guard);
            crate::budget::charge(st.get(), crate::budget::columns_bytes(&cols, final_rows));
            st.check_cancel()?;
        }
    }
    let rows = if cols.first().is_some_and(|c| !c.is_empty()) {
        ResultSet::new(schema, vec![rizzdb_core::ResultBatch::new(cols)])
    } else {
        ResultSet::new(schema, Vec::new())
    };
    Ok(FacetRows {
        total,
        row_ids: page,
        rows,
    })
}

/// Returns `true` when `row` lies strictly after `cursor` under `keys`'s ordering.
fn is_strictly_after(row: &[Value], cursor: &[Value], keys: &[(ColumnId, crate::Order)]) -> bool {
    for ((v, c), (_, o)) in row.iter().zip(cursor).zip(keys) {
        let ord = o.cmp_values(v, c);
        if ord.is_ne() {
            return ord.is_gt();
        }
    }
    false
}

/// The most rows a sorted page may skip and keep for the ordered-index walk.
const WALK_PAGE_MAX: usize = 4_096;

/// Returns the page `(offset, limit)` (or keyset slice strictly after `after`) of
/// the rows `set` (the query's rows, exact), ordered by `keys` then `RowId`; without keys, by
/// BM25 relevance for a full-text query, else by `RowId`.
#[allow(clippy::too_many_arguments)]
fn page_of_set(
    reader: &impl Reader,
    q: &FacetQuery,
    plan: &FacetPlan,
    whole: &FacetRequest,
    keys: &[(ColumnId, crate::Order)],
    set: &Candidates,
    after: Option<&[Value]>,
    (offset, limit): (usize, usize),
) -> Result<Vec<RowId>> {
    let take_n = offset.saturating_add(limit);
    let total = usize::try_from(set.len()).unwrap_or(usize::MAX);
    if limit == 0 || offset >= total {
        return Ok(Vec::new());
    }
    if keys.is_empty() {
        return Ok(match &q.text {
            Some((index, text)) => reader
                .fts_rank(index, text, Some(set), take_n)?
                .into_iter()
                .skip(offset)
                .take(limit)
                .collect(),
            None => set
                .iter()
                .skip(offset)
                .take(limit)
                .map(RowId::new)
                .collect(),
        });
    }
    if let Some(page) = page_by_values(reader, plan, whole, keys, after, offset, limit)? {
        return Ok(page);
    }
    if let Some(ids) = walk_pk_sorted(reader, plan, keys, set, after, take_n)? {
        return Ok(ids.into_iter().skip(offset).take(limit).collect());
    }
    let by_keys = |a: &(Vec<Value>, RowId), b: &(Vec<Value>, RowId)| {
        cmp_sort_keys(&a.0, a.1, &b.0, b.1, keys)
    };
    if let Some(mut entries) = walk_sorted(reader, plan, whole, keys, set, after, take_n)? {
        profile::count(profile::Counter::SortRows, entries.len() as u64);
        entries.sort_by(by_keys);
        return Ok(entries
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(_, id)| id)
            .collect());
    }
    page_of_candidates_by_columns(reader, plan, keys, set, after, offset, limit)
}

/// Selects the page `(offset, limit)` (or keyset slice strictly after `after`) of `set` ordered
/// by `keys` then `RowId` by fetching only the `keys` columns for the rows in `set`.
fn page_of_candidates_by_columns(
    reader: &impl Reader,
    plan: &FacetPlan,
    keys: &[(ColumnId, crate::Order)],
    set: &Candidates,
    after: Option<&[Value]>,
    offset: usize,
    limit: usize,
) -> Result<Vec<RowId>> {
    let st = reader.statement();
    let take_n = offset.saturating_add(limit);
    if limit == 0 || set.is_empty() {
        return Ok(Vec::new());
    }
    let mut columns: Vec<ColumnId> = keys.iter().map(|(c, _)| *c).collect();
    columns.sort_unstable();
    columns.dedup();
    let layout = Layout(&columns);
    if set.len() > 4_096 {
        let orders: std::sync::Arc<[crate::Order]> = keys.iter().map(|(_, o)| *o).collect();
        let metered = st.get().metered();
        let mut guard = crate::budget::BudgetGuard::new(&st);
        let item_bytes = |key: &[Value]| -> usize {
            std::mem::size_of::<FacetSortItem>()
                + key.iter().map(crate::budget::value_bytes).sum::<usize>()
        };
        let mut chunk_ids: Vec<RowId> = Vec::with_capacity(4_096);
        let mut iter = set.iter();
        const FACET_TOP_K_MAX: usize = 4_096;
        if take_n <= FACET_TOP_K_MAX {
            let mut heap: std::collections::BinaryHeap<FacetSortItem> =
                std::collections::BinaryHeap::with_capacity(take_n.min(256));
            loop {
                chunk_ids.clear();
                for seq in iter.by_ref().take(4_096) {
                    chunk_ids.push(RowId::new(seq));
                }
                if chunk_ids.is_empty() {
                    break;
                }
                st.check_cancel()?;
                // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
                let batch = reader.fetch_rows_columns(plan.table, &chunk_ids, &columns)?;
                let mut batch_guard = crate::budget::BudgetGuard::new(&st);
                if metered {
                    batch_guard.reserve(crate::budget::batch_bytes(&batch))?;
                }
                profile::count(profile::Counter::SortRows, batch.row_ids.len() as u64);
                for r in 0..batch.row_ids.len() {
                    if (r & 0x3ff) == 0 {
                        st.check_cancel()?;
                    }
                    let key: Vec<Value> = keys
                        .iter()
                        .map(|(c, _)| layout.column(&batch, *c).get(r))
                        .collect();
                    if let Some(cursor) = after
                        && !is_strictly_after(&key, cursor, keys)
                    {
                        continue;
                    }
                    let cand = FacetSortItem {
                        key,
                        id: batch.row_ids[r],
                        orders: std::sync::Arc::clone(&orders),
                    };
                    if heap.len() < take_n {
                        if metered {
                            guard.reserve(item_bytes(&cand.key))?;
                        }
                        heap.push(cand);
                    } else if let Some(worst) = heap.peek()
                        && cand < *worst
                    {
                        let new_b = if metered { item_bytes(&cand.key) } else { 0 };
                        let old_b = if metered { item_bytes(&worst.key) } else { 0 };
                        if metered && new_b > old_b {
                            guard.reserve(new_b - old_b)?;
                        }
                        let _ = heap.pop();
                        heap.push(cand);
                        if metered && old_b > new_b {
                            guard.release(old_b - new_b);
                        }
                    }
                }
            }
            return Ok(heap
                .into_sorted_vec()
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|it| it.id)
                .collect());
        } else {
            let mut selected: Vec<(Vec<Value>, RowId)> = Vec::new();
            loop {
                chunk_ids.clear();
                for seq in iter.by_ref().take(4_096) {
                    chunk_ids.push(RowId::new(seq));
                }
                if chunk_ids.is_empty() {
                    break;
                }
                st.check_cancel()?;
                // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
                let batch = reader.fetch_rows_columns(plan.table, &chunk_ids, &columns)?;
                let mut batch_guard = crate::budget::BudgetGuard::new(&st);
                if metered {
                    batch_guard.reserve(crate::budget::batch_bytes(&batch))?;
                }
                profile::count(profile::Counter::SortRows, batch.row_ids.len() as u64);
                let mut chunk_bytes = 0usize;
                for r in 0..batch.row_ids.len() {
                    if (r & 0x3ff) == 0 {
                        st.check_cancel()?;
                    }
                    let key: Vec<Value> = keys
                        .iter()
                        .map(|(c, _)| layout.column(&batch, *c).get(r))
                        .collect();
                    if let Some(cursor) = after
                        && !is_strictly_after(&key, cursor, keys)
                    {
                        continue;
                    }
                    if metered {
                        chunk_bytes = chunk_bytes.saturating_add(item_bytes(&key));
                    }
                    selected.push((key, batch.row_ids[r]));
                }
                if metered && chunk_bytes > 0 {
                    guard.reserve(chunk_bytes)?;
                }
            }
            selected.sort_by(|(ka, ida), (kb, idb)| {
                for (((_, o), a), b) in keys.iter().zip(ka).zip(kb) {
                    let ord = o.cmp_values(a, b);
                    if ord.is_ne() {
                        return ord;
                    }
                }
                ida.cmp(idb)
            });
            return Ok(selected
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|(_, id)| id)
                .collect());
        }
    }
    let mut ids_guard = crate::budget::BudgetGuard::new(&st);
    if st.get().metered() {
        ids_guard.reserve((set.len() as usize).saturating_mul(std::mem::size_of::<RowId>()))?;
    }
    let ids: Vec<RowId> = set.iter().map(RowId::new).collect();
    // whole-read: the sort needs every candidate's keys; the ids are reserved first and the fetch charges the pool per work batch.
    let batch = reader.fetch_rows_columns(plan.table, &ids, &columns)?;
    crate::budget::charge_batch(st.get(), &batch);
    st.check_cancel()?;
    // The rows by position: a comparison reads the sort columns in place (no key per row).
    // A sort column of integers without NULLs compares its stored values (their order is
    // the values').
    let ints: Vec<Option<&[i64]>> = keys
        .iter()
        .map(|(c, _)| {
            let column = layout.column(&batch, *c);
            match column.data() {
                rizzdb_core::ColumnVec::Int64(v) if column.validity().iter().all(|x| *x) => {
                    Some(v.as_slice())
                }
                _ => None,
            }
        })
        .collect();
    let by_position = |a: &u32, b: &u32| {
        let (a, b) = (*a as usize, *b as usize);
        for ((c, o), ints) in keys.iter().zip(&ints) {
            let ord = match ints {
                Some(v) => {
                    let ord = v[a].cmp(&v[b]);
                    if o.is_desc() { ord.reverse() } else { ord }
                }
                None => {
                    let column = layout.column(&batch, *c);
                    o.cmp_values(&column.get(a), &column.get(b))
                }
            };
            if ord.is_ne() {
                return ord;
            }
        }
        batch.row_ids[a].cmp(&batch.row_ids[b])
    };
    let row_is_after = |r: usize, cursor: &[Value]| -> bool {
        for (((c, o), ints), cur) in keys.iter().zip(&ints).zip(cursor) {
            let ord = match (ints, cur) {
                (Some(v), Value::Int64(cv)) => {
                    let ord = v[r].cmp(cv);
                    if o.is_desc() { ord.reverse() } else { ord }
                }
                _ => o.cmp_values(&layout.column(&batch, *c).get(r), cur),
            };
            if ord.is_ne() {
                return ord.is_gt();
            }
        }
        false
    };
    // The first `take_n` rows in one pass: a buffer of at most `2 · take_n` rows, cut to the
    // best `take_n` when full; a row after the kept `take_n`-th is passed over with one
    // comparison.
    let n = u32::try_from(batch.row_ids.len()).expect("a batch's rows");
    profile::count(profile::Counter::SortRows, u64::from(n));
    let cap = take_n.saturating_mul(2).min(n as usize);
    let mut rows: Vec<u32> = Vec::with_capacity(cap);
    st.get().reserve(cap * std::mem::size_of::<u32>())?;
    let mut worst: Option<u32> = None;
    for r in 0..n {
        if (r & 0x3ff) == 0 {
            st.check_cancel()?;
        }
        if let Some(cursor) = after
            && !row_is_after(r as usize, cursor)
        {
            continue;
        }
        if let Some(w) = worst
            && by_position(&r, &w).is_gt()
        {
            continue;
        }
        rows.push(r);
        if rows.len() == cap && take_n < n as usize {
            rows.select_nth_unstable_by(take_n - 1, by_position);
            rows.truncate(take_n);
            worst = Some(rows[take_n - 1]);
        }
    }
    rows.sort_by(by_position);
    Ok(rows
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|r| batch.row_ids[r as usize])
        .collect())
}

/// The most values of the sort column a page may span for [`page_by_values`].
const PAGE_VALUES_MAX: usize = 64;

/// Returns the page of `whole`'s rows whose leading sort column `keys[0]` has a
/// bitmap index and no condition in the query: the column's counts under `whole` identify the
/// exact value buckets the page spans, and each spanning bucket is resolved in `RowId` order (when
/// `keys.len() == 1`) or ordered by `keys[1..]` via PK walk, ordered-index walk, or bucket-only
/// column sort. `None` when `keys[0]` is not eligible, the page spans more than
/// [`PAGE_VALUES_MAX`] values, or an index does not cover the snapshot.
#[allow(clippy::too_many_arguments)]
fn page_by_values(
    reader: &impl Reader,
    plan: &FacetPlan,
    whole: &FacetRequest,
    keys: &[(ColumnId, crate::Order)],
    after: Option<&[Value]>,
    offset: usize,
    limit: usize,
) -> Result<Option<Vec<RowId>>> {
    let st = reader.statement();
    let Some(&(c, order)) = keys.first() else {
        return Ok(None);
    };
    let tail = &keys[1..];
    if matches!(
        plan.def.columns[c.index()].data_type,
        rizzdb_core::DataType::Float32 | rizzdb_core::DataType::Float64
    ) {
        return Ok(None);
    }
    // A condition on the column (a selection, a filter conjunct, a range) reads it.
    if plan.needed.contains(&c) || plan.banded.contains_key(&c) {
        return Ok(None);
    }
    let indexes = reader.indexes_of(plan.table);
    let Some((index, position)) = bitmap_index_on(&plan.def, &indexes, c) else {
        return Ok(None);
    };
    let at = IndexColumn::new(index.id, position);
    let not_covered = |e: Error| match e {
        Error::NotCovered { .. } => Ok(None),
        e => Err(e),
    };
    let mut counted = whole.clone();
    counted.counts = vec![at];
    let counts = match reader.try_facet_counts_filtered(&counted) {
        Ok(counts) => counts,
        Err(e) => return not_covered(e),
    };
    let mut values = counts.columns.into_iter().next().unwrap_or_default();
    values.sort_by(|a, b| order.cmp_values(&a.0, &b.0));
    if let Some(cursor) = after {
        let lead_after = &cursor[0];
        let tail_after = &cursor[1..];
        let mut page = Vec::with_capacity(limit.min(1024));
        let mut visited = 0usize;
        for (value, _n) in values {
            if page.len() >= limit {
                break;
            }
            let ord = order.cmp_values(&value, lead_after);
            let bucket_after = match ord {
                std::cmp::Ordering::Less => continue,
                std::cmp::Ordering::Equal if tail.is_empty() => continue,
                std::cmp::Ordering::Equal => Some(tail_after),
                std::cmp::Ordering::Greater => None,
            };
            visited += 1;
            if visited > PAGE_VALUES_MAX {
                return Ok(None);
            }
            let left = limit - page.len();
            let mut of_value = whole.clone();
            of_value.counts.clear();
            of_value
                .filters
                .push(FacetSelect::new(at.index, at.position, vec![value]));
            let rows = match reader.try_facet_matched_rows(&of_value) {
                Ok(Some(rows)) => rows,
                Ok(None) => return Ok(None),
                Err(e) => return not_covered(e),
            };
            if tail.is_empty() {
                page.extend(rows.iter().take(left).map(RowId::new));
            } else if let Some(ids) = walk_pk_sorted(reader, plan, tail, &rows, bucket_after, left)?
            {
                page.extend(ids.into_iter().take(left));
            } else if let Some(mut entries) =
                walk_sorted(reader, plan, &of_value, tail, &rows, bucket_after, left)?
            {
                let by_tail = |a: &(Vec<Value>, RowId), b: &(Vec<Value>, RowId)| {
                    cmp_sort_keys(&a.0, a.1, &b.0, b.1, tail)
                };
                profile::count(profile::Counter::SortRows, entries.len() as u64);
                entries.sort_by(by_tail);
                page.extend(entries.into_iter().take(left).map(|(_, id)| id));
            } else {
                page.extend(page_of_candidates_by_columns(
                    reader,
                    plan,
                    tail,
                    &rows,
                    bucket_after,
                    0,
                    left,
                )?);
            }
            st.check_cancel()?;
        }
        return Ok(Some(page));
    }

    // The values the page spans, each with the rows to skip and to keep of it.
    let mut spans: Vec<(Value, usize, usize)> = Vec::new();
    let (mut before, mut left) = (0usize, limit);
    for (value, n) in values {
        if left == 0 {
            break;
        }
        let skip = offset.saturating_sub(before).min(n);
        let keep = (n - skip).min(left);
        if keep > 0 {
            spans.push((value, skip, keep));
            left -= keep;
        }
        before += n;
    }
    if spans.len() > PAGE_VALUES_MAX {
        return Ok(None);
    }
    let mut page = Vec::with_capacity(limit.min(1024));
    for (value, skip, keep) in spans {
        let mut of_value = whole.clone();
        of_value.counts.clear();
        of_value
            .filters
            .push(FacetSelect::new(at.index, at.position, vec![value]));
        let rows = match reader.try_facet_matched_rows(&of_value) {
            Ok(Some(rows)) => rows,
            Ok(None) => return Ok(None),
            Err(e) => return not_covered(e),
        };
        if tail.is_empty() {
            page.extend(rows.iter().skip(skip).take(keep).map(RowId::new));
        } else {
            let bucket_take = skip.saturating_add(keep);
            if let Some(ids) = walk_pk_sorted(reader, plan, tail, &rows, None, bucket_take)? {
                page.extend(ids.into_iter().skip(skip).take(keep));
            } else if let Some(mut entries) =
                walk_sorted(reader, plan, &of_value, tail, &rows, None, bucket_take)?
            {
                let by_tail = |a: &(Vec<Value>, RowId), b: &(Vec<Value>, RowId)| {
                    cmp_sort_keys(&a.0, a.1, &b.0, b.1, tail)
                };
                profile::count(profile::Counter::SortRows, entries.len() as u64);
                entries.sort_by(by_tail);
                page.extend(entries.into_iter().skip(skip).take(keep).map(|(_, id)| id));
            } else {
                page.extend(page_of_candidates_by_columns(
                    reader, plan, tail, &rows, None, skip, keep,
                )?);
            }
        }
        st.check_cancel()?;
    }
    Ok(Some(page))
}

/// Walks the primary-key tree in ASC or DESC order filtered by `set` when `keys` starts with all
/// primary-key columns in one direction (non-`Float64`) and `set` is dense enough for an early-stop
/// key-tree walk to beat reading `keys` columns for every row in `set`.
fn walk_pk_sorted(
    reader: &impl Reader,
    plan: &FacetPlan,
    keys: &[(ColumnId, crate::Order)],
    set: &Candidates,
    after: Option<&[Value]>,
    take_n: usize,
) -> Result<Option<Vec<RowId>>> {
    let pk = &plan.def.primary_key;
    let Some(pk_id) = plan.def.primary_key_index else {
        return Ok(None);
    };
    if take_n > WALK_PAGE_MAX || pk.is_empty() || keys.len() < pk.len() {
        return Ok(None);
    }
    if after.is_some() && keys.len() != pk.len() {
        return Ok(None);
    }
    let desc = keys[0].1.is_desc();
    let matches_pk = pk.iter().zip(keys.iter()).all(|(&pk_col, &(c, o))| {
        c == pk_col
            && o.is_desc() == desc
            && !matches!(
                plan.def.columns[pk_col.index()].data_type,
                rizzdb_core::DataType::Float32 | rizzdb_core::DataType::Float64
            )
    });
    if !matches_pk {
        return Ok(None);
    }
    let range = if let Some(cursor) = after {
        if cursor.iter().any(|v| matches!(v, Value::Null)) {
            return Ok(None);
        }
        let built = if desc {
            rizzdb_core::KeyRange::from_values(
                &plan.def,
                std::ops::Bound::Unbounded,
                std::ops::Bound::Excluded(cursor),
            )
        } else {
            rizzdb_core::KeyRange::from_values(
                &plan.def,
                std::ops::Bound::Excluded(cursor),
                std::ops::Bound::Unbounded,
            )
        };
        let Ok(r) = built else {
            return Ok(None);
        };
        if r.is_empty() {
            return Ok(Some(Vec::new()));
        }
        Some(r.to_index_range())
    } else {
        None
    };
    let Some(rows) = reader.table_rows_estimate(plan.table) else {
        return Ok(None);
    };
    let (n, kept) = (take_n as u64, set.len());
    let expected = n.saturating_mul(rows) / kept.max(1);
    if expected.saturating_mul(16) > kept {
        return Ok(None);
    }
    let bound = usize::try_from(
        expected
            .saturating_mul(4)
            .max(4_096)
            .min((kept / 8).max(4_096)),
    )
    .unwrap_or(usize::MAX);
    let res = match &range {
        Some(r) => reader.index_entries_within_range(pk_id, r, desc, take_n, pk.len(), set, bound),
        None => reader.index_entries_within(pk_id, desc, take_n, pk.len(), set, bound),
    };
    match res {
        Ok(Some(entries)) => Ok(Some(entries.into_iter().map(|(_, id)| id).collect())),
        Ok(None) | Err(Error::NotCovered { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Returns the first `take_n` rows of `set` in the order of `keys`, with their ties,
/// from an ordered index that starts with any single-value equality prefix pinned in `whole`
/// followed by `keys`: each row's sort values and id, unsorted within ties. `None` when no index
/// fits, when the set is too sparse for a walk to pay, or when the walk ran past its bound.
fn walk_sorted(
    reader: &impl Reader,
    plan: &FacetPlan,
    whole: &FacetRequest,
    keys: &[(ColumnId, crate::Order)],
    set: &Candidates,
    after: Option<&[Value]>,
    take_n: usize,
) -> Result<Option<rizzdb_txn::IndexEntries>> {
    let st = reader.statement();
    if take_n > WALK_PAGE_MAX || keys.is_empty() {
        return Ok(None);
    }
    if let Some(cursor) = after
        && cursor.iter().any(|v| matches!(v, Value::Null))
    {
        return Ok(None);
    }
    let plain = keys.iter().all(|(c, _)| {
        let column = &plan.def.columns[c.index()];
        !column.nullable
            && !matches!(
                column.data_type,
                rizzdb_core::DataType::Float32 | rizzdb_core::DataType::Float64
            )
    });
    if !plain {
        return Ok(None);
    }
    let Some(table_rows) = reader.table_rows_estimate(plan.table) else {
        return Ok(None);
    };
    let indexes = reader.indexes_of(plan.table);
    let mut pinned_eq: BTreeMap<ColumnId, Value> = BTreeMap::new();
    for sel in whole.filters.iter().chain(&whole.selections) {
        if sel.range.is_some() || sel.values.len() != 1 || sel.values[0] == Value::Null {
            continue;
        }
        let Some(idx) = indexes.iter().find(|i| i.id == sel.index) else {
            continue;
        };
        let Some(bcol) = idx.bitmap_positions().get(usize::from(sel.position)) else {
            continue;
        };
        if bcol.bands.is_some() {
            continue;
        }
        if matches!(
            plan.def.columns[bcol.column.index()].data_type,
            rizzdb_core::DataType::Float32 | rizzdb_core::DataType::Float64
        ) {
            continue;
        }
        pinned_eq
            .entry(bcol.column)
            .or_insert_with(|| sel.values[0].clone());
    }

    let mut best: Option<(
        u64,
        rizzdb_core::IndexDef,
        bool,
        rizzdb_core::KeyRange,
        usize,
    )> = None;
    for i in indexes {
        if !i.is_ordered() || !reader.index_readable(i.id) {
            continue;
        }
        let cols = i.ordered_columns();
        let mut eq = Vec::new();
        for c in cols {
            match pinned_eq.get(c) {
                Some(v) => eq.push(v.clone()),
                None => break,
            }
        }
        // Try matching after the longest pinned equality prefix first, then fallback to prefix 0.
        let candidates = if eq.is_empty() {
            [0usize, 0usize]
        } else {
            [eq.len(), 0usize]
        };
        let mut chosen = None;
        for &m in &candidates {
            if let Some(reverse) =
                crate::facets::support::match_ordered_direction(&plan.def, &i, m, keys)
            {
                chosen = Some((m, reverse));
                break;
            }
            if m == 0 {
                break;
            }
        }
        let Some((m, reverse)) = chosen else {
            continue;
        };
        let range = if let Some(cursor) = after {
            let index_cols = i.ordered_index_columns(&plan.def);
            match rizzdb_core::KeyRange::index_tuple(&index_cols, &eq[..m], cursor, !reverse, false)
            {
                Ok(r) => r,
                Err(_) => continue,
            }
        } else if m > 0 {
            let index_cols = i.ordered_index_columns(&plan.def);
            match rizzdb_core::KeyRange::index_prefix(&index_cols, &eq[..m]) {
                Ok(r) => r,
                Err(_) => continue,
            }
        } else {
            rizzdb_core::KeyRange::all()
        };
        if range.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let est_rows = if m > 0 || after.is_some() {
            reader
                .ordered_range_estimate(i.id, &range)
                .map_or(table_rows, |e| e.min(table_rows))
        } else {
            table_rows
        };
        if best.as_ref().is_none_or(|(b, _, _, _, _)| est_rows < *b) {
            best = Some((est_rows, i, reverse, range, m));
        }
    }
    let Some((range_rows, index, reverse, range, eq_m)) = best else {
        return Ok(None);
    };
    let (n, kept) = (take_n as u64, set.len());
    let expected = n.saturating_mul(range_rows) / kept.max(1);
    if expected.saturating_mul(16) > kept {
        return Ok(None);
    }
    // The rows kept may all lie late in the order (headphones are not the dearest products):
    // the walk stops after four times the entries a uniform spread needs (at least 4,096, at
    // most an eighth of the set's size), so a walk that fails costs a fraction of reading the
    // set's sort column, which follows (measured warm: an entry ~0.3 µs, a row's column
    // ~0.06 µs).
    let bound = usize::try_from(
        expected
            .saturating_mul(4)
            .max(4_096)
            .min((kept / 8).max(4_096)),
    )
    .unwrap_or(usize::MAX);
    let walk = reader.index_entries_within_range(
        index.id,
        &range,
        reverse,
        take_n,
        eq_m + keys.len(),
        set,
        bound,
    );
    match walk {
        Ok(Some(entries)) => {
            // The entries returned are held by the caller while it reads their rows.
            let entries: rizzdb_txn::IndexEntries = entries
                .into_iter()
                .map(|(tuple, id)| (tuple[eq_m..eq_m + keys.len()].to_vec(), id))
                .collect();
            st.get().reserve(
                entries
                    .iter()
                    .map(|(tuple, _)| crate::budget::row_values_bytes(tuple).saturating_add(16))
                    .sum(),
            )?;
            Ok(Some(entries))
        }
        Ok(None) | Err(Error::NotCovered { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

fn cmp_sort_keys(
    a: &[Value],
    ra: RowId,
    b: &[Value],
    rb: RowId,
    keys: &[(ColumnId, crate::Order)],
) -> std::cmp::Ordering {
    for ((x, y), (_, o)) in a.iter().zip(b).zip(keys) {
        let ord = o.cmp_values(x, y);
        if ord.is_ne() {
            return ord;
        }
    }
    ra.cmp(&rb)
}

#[derive(Clone, Eq, PartialEq)]
struct FacetSortItem {
    key: Vec<Value>,
    id: RowId,
    orders: std::sync::Arc<[crate::Order]>,
}

impl Ord for FacetSortItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        for ((x, y), o) in self.key.iter().zip(&other.key).zip(self.orders.iter()) {
            let ord = o.cmp_values(x, y);
            if ord.is_ne() {
                return ord;
            }
        }
        self.id.cmp(&other.id)
    }
}

impl PartialOrd for FacetSortItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The rows of `batch` the plan selects: the filter, every selection and the full-text match.
pub(super) fn plan_select(
    plan: &FacetPlan,
    batch: &Batch,
    layout: &Layout<'_>,
) -> Result<Vec<usize>> {
    let mut rows = rizzdb_exec::kernels::select(plan.filter.as_ref(), batch, layout)?;
    if let Some(set) = &plan.rows {
        rows.retain(|&r| set.contains(batch.row_ids[r].sequence));
    }
    if let Some(not) = &plan.rows_not {
        rows.retain(|&r| !not.contains(batch.row_ids[r].sequence));
    }
    rows.retain(|&r| {
        plan.selections
            .iter()
            .all(|(c, values)| values.contains(&plan.code(*c, layout.column(batch, *c).get(r))))
            && plan.json_ranges.iter().all(|(c, path, ty, range)| {
                match_json_row_range(&layout.column(batch, *c).get(r), path, *ty, range)
            })
            && plan.json_selections.iter().all(|(c, path, values)| {
                match_json_row_values(&layout.column(batch, *c).get(r), path, values)
            })
    });
    Ok(rows)
}

/// A bitmap request for the rows `rows` of the plan's table alone: the lowest position of its
/// first bitmap index counted, so the engine captures a root (`None`: no bitmap index).
pub(super) fn rows_request(
    reader: &impl Reader,
    plan: &FacetPlan,
    rows: Candidates,
) -> Option<FacetRequest> {
    let index = reader
        .indexes_of(plan.table)
        .into_iter()
        .find(|i| !i.bitmap_positions().is_empty())?;
    Some(FacetRequest {
        table: plan.table,
        rows: Some(rows),
        rows_not: None,
        filters: Vec::new(),
        selections: Vec::new(),
        counts: vec![IndexColumn::new(index.id, 0)],
    })
}

type BatchIter<'r> = Box<dyn Iterator<Item = Result<Batch>> + 'r>;

/// The candidate batches of `columns`: the request's candidates, or the table's scan.
pub(super) fn candidate_batches<'r>(
    reader: &'r impl Reader,
    plan: &FacetPlan,
    request: Option<&FacetRequest>,
    columns: &'r [ColumnId],
) -> Result<BatchIter<'r>> {
    let st = reader.statement();
    if let Some(r) = request {
        match reader.facet_candidate_ids(r, false) {
            Ok(Some(ids)) => {
                let table = plan.table;
                let metered = st.get().metered();
                let mut ids_guard = crate::budget::BudgetGuard::new(&st);
                if metered {
                    ids_guard.reserve(ids.len().saturating_mul(std::mem::size_of::<RowId>()))?;
                }
                let mut pos = 0usize;
                let iter = std::iter::from_fn(move || {
                    let _keep = &ids_guard;
                    if pos >= ids.len() {
                        return None;
                    }
                    if let Err(e) = st.check_cancel() {
                        pos = ids.len();
                        return Some(Err(e));
                    }
                    let end = (pos + 4_096).min(ids.len());
                    let chunk = &ids[pos..end];
                    pos = end;
                    // whole-read: a chunk of at most 4,096 ids, cancellation polled per chunk.
                    match reader.fetch_rows_columns(table, chunk, columns) {
                        Ok(batch) => {
                            if metered {
                                let mut bg = crate::budget::BudgetGuard::new(&st);
                                if let Err(e) = bg.reserve(crate::budget::batch_bytes(&batch)) {
                                    pos = ids.len();
                                    return Some(Err(e));
                                }
                            }
                            Some(Ok(batch))
                        }
                        Err(e) => {
                            pos = ids.len();
                            Some(Err(e))
                        }
                    }
                });
                return Ok(Box::new(iter));
            }
            Ok(None) => match reader.try_facet_candidates(r, columns) {
                Ok(batch) => {
                    crate::budget::charge_batch(st.get(), &batch);
                    st.check_cancel()?;
                    return Ok(Box::new(std::iter::once(Ok(batch))));
                }
                Err(Error::NotCovered { .. }) => {}
                Err(e) => return Err(e),
            },
            Err(Error::NotCovered { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    if plan.def.storage != TableStorage::Reference {
        reader.table_columns(plan.table, columns, &[])
    } else {
        reader.rows(plan.table, columns)
    }
}
