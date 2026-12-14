//! Execution: scan to a `Batch` in `RowId` order, filter to a selection vector, aggregate or
//! project, then sort a permutation, limit it and move or gather the output columns (ADR-0021).

use std::cmp::Ordering;

pub(crate) use crate::aggregate::Aggregator;
use crate::{AccessPath, BoundQuery, Order, Query, ResultSet};
use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::{
    Batch, Column, ColumnVec, DataType, Error, Result, ResultBatch, Row, RowId, Value,
};

use crate::budget::{ExecCtx, VecAllocExt as _};
use crate::coop::{CooperativeInput, CooperativeOp};
use crate::kernels::{Layout, select};
use crate::operators::{FilterProjectOp, Operator, SortOp, TOP_K_MAX_LIMIT, TopKOp};
use crate::plan::{ExtremeSource, Plan, Scan, plan};
use crate::reader::{Batches, Reader};

/// How a query was executed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trace {
    /// The path that answered.
    pub path: AccessPath,
    /// Whether automatic selection fell back to the row store after `NotCovered`.
    pub fallback: bool,
    /// Output columns moved out of the scan or aggregate batch without a copy.
    pub moved_columns: u32,
    /// Output columns produced by `Column::gather`.
    pub gathered_columns: u32,
    /// Scan batches consumed (a streamed scan's batches; 1 for a one-batch scan).
    pub batches: usize,
    /// Rows an ordered-index read materialized (the kept entries' rows; 0 for
    /// other paths).
    pub rows_fetched: usize,
}

/// How the output columns were built: `moved + gathered` is the number of output columns for
/// a non-empty result and 0 for an empty one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Moves {
    pub moved: u32,
    pub gathered: u32,
}

fn rows_to_batch(plan: &Plan, mut rows: Vec<(RowId, Row)>) -> Batch {
    // Sorted by RowId: scan_range returns key order, and float sums depend on row order.
    rows.sort_by_key(|(id, _)| *id);
    let mut columns: Vec<Column> = plan
        .needed
        .iter()
        .map(|c| Column::with_capacity(plan.def.columns[c.index()].data_type, rows.len()))
        .collect();
    let mut row_ids = Vec::with_capacity(rows.len());
    for (id, row) in &rows {
        row_ids.push(*id);
        for (col, c) in columns.iter_mut().zip(&plan.needed) {
            col.push(row.slot(&plan.def, *c));
        }
    }
    Batch { row_ids, columns }
}

/// A batch in key order put into `RowId` order, as every scan gives its rows (float sums
/// depend on the row order).
fn by_row_id(batch: Batch) -> Batch {
    if batch.row_ids.windows(2).all(|w| w[0] <= w[1]) {
        return batch;
    }
    let mut rows: Vec<usize> = (0..batch.row_ids.len()).collect();
    rows.sort_by_key(|i| batch.row_ids[*i]);
    Batch {
        row_ids: rows.iter().map(|i| batch.row_ids[*i]).collect(),
        columns: batch.columns.iter().map(|c| c.gather(&rows)).collect(),
    }
}

/// What a scan yields: one batch, or a stream of batches in `RowId` order
/// (`Scan::TableColumns`, `Scan::RowFull`).
pub(crate) enum Input<'r> {
    One(Option<Batch>),
    Stream(Batches<'r>),
}

/// Checks whether an `OrderedIndex` scan with `m` equality-prefix columns matches `plan.query`'s
/// `ORDER BY` direction so chunked early-stopping filter+limit pushdown can be used safely.
fn ordered_filter_limit_match(
    plan: &Plan,
    index: &rizzdb_core::IndexDef,
    m: usize,
) -> Option<(bool, std::ops::Range<usize>)> {
    let order: Vec<(rizzdb_core::ColumnId, Order)> = plan
        .query
        .order_by
        .iter()
        .map(|(p, o)| (plan.query.select[*p], *o))
        .collect();
    crate::plan::match_ordered_order(&plan.def, index, m, &order)
}

/// Checks whether a `RowRange` scan with leading-key bounds `(lower, upper)` matches
/// `plan.query`'s `ORDER BY` direction so chunked early-stopping filter+limit pushdown can run.
fn pk_filter_limit_match(
    plan: &Plan,
    lower: &std::ops::Bound<Value>,
    upper: &std::ops::Bound<Value>,
) -> Option<(bool, std::ops::Range<usize>)> {
    let order: Vec<(rizzdb_core::ColumnId, Order)> = plan
        .query
        .order_by
        .iter()
        .map(|(p, o)| (plan.query.select[*p], *o))
        .collect();
    crate::plan::match_pk_order(&plan.def, lower, upper, &order)
}

/// Runs the plan's scan: rows of the needed columns in `RowId` order, overlay applied, wrapped
/// in a [`CooperativeInput`] enforcing batch-boundary cancellation by construction.
fn scan<'r, R: Reader>(
    reader: &'r R,
    plan: &'r Plan,
    ctx: &ExecCtx,
) -> Result<CooperativeInput<'r>> {
    ctx.check_cancel()?;
    let t = plan.table;
    let wrap = |input| CooperativeInput::new(input, ctx.clone());
    Ok(wrap(Input::One(Some(match &plan.scan {
        Scan::RowPoint { key } => {
            let mut columns: Vec<Column> = plan
                .needed
                .iter()
                .map(|c| Column::with_capacity(plan.def.columns[c.index()].data_type, 1))
                .collect();
            let mut row_ids = Vec::new();
            if let Some((id, values)) =
                reader.get_by_pk_projected(t, std::slice::from_ref(key), &plan.needed)?
            {
                row_ids.push(id);
                for (col, v) in columns.iter_mut().zip(&values) {
                    col.push(v);
                }
            }
            ctx.set_rows_fetched(row_ids.len());
            Batch { row_ids, columns }
        }
        Scan::RowPoints { keys } => {
            let batch = reader.get_many_by_pk_batch(t, keys, &plan.needed)?;
            ctx.set_rows_fetched(batch.row_ids.len());
            batch
        }
        Scan::RowRange { range, .. } if range.is_empty() => rows_to_batch(plan, Vec::new()),
        Scan::RowRange {
            range,
            lower,
            upper,
            keep,
        } => {
            if !matches!(keep, rizzdb_txn::IndexKeep::All) {
                let batch = reader.scan_range_keep_columns(t, range, keep, &plan.needed)?;
                ctx.set_rows_fetched(batch.row_ids.len());
                return Ok(wrap(Input::One(Some(batch))));
            }
            if !plan.query.is_aggregate()
                && !plan.query.order_by.is_empty()
                && let Some(limit) = plan.query.limit
                && let Some(res) = plan.residual.as_ref()
                && let Some((desc, tie)) = pk_filter_limit_match(plan, lower, upper)
            {
                let indexes = reader.indexes_of(t);
                let prefilter = crate::plan::bitmap_prefilter_scan(t, &plan.def, &indexes, res);
                let (prefilter_scan, prefilter_exact) = match &prefilter {
                    Some((s, exact)) => (Some(s), *exact),
                    None => (None, false),
                };
                let mut pred = |row: &rizzdb_core::Row| {
                    matches!(
                        crate::sql::binder::eval_table_row_expr(res, &plan.def, row),
                        rizzdb_core::Value::Bool(true)
                    )
                };
                let mut pred_columns = Vec::new();
                res.columns(&mut pred_columns);
                let batch = reader.scan_range_filter_limit_columns(
                    t,
                    range,
                    desc,
                    limit,
                    &tie,
                    prefilter_scan,
                    prefilter_exact,
                    &pred_columns,
                    &plan.needed,
                    &mut pred,
                )?;
                ctx.check_cancel()?;
                ctx.set_rows_fetched(batch.row_ids.len());
                batch
            } else {
                match reader.scan_range_columns(t, range, &plan.needed)? {
                    Some(batch) => by_row_id(batch),
                    None => rows_to_batch(plan, reader.scan_range(t, range)?),
                }
            }
        }
        Scan::RowFull => return Ok(wrap(Input::Stream(reader.rows(t, &plan.needed)?))),
        Scan::Bitmap { .. } if plan.forced => {
            let scan = plan.scan.bitmap_scan(t).expect("a bitmap scan");
            reader.bitmap_scan(&scan, &plan.needed)?
        }
        Scan::Bitmap { .. } => {
            let scan = plan.scan.bitmap_scan(t).expect("a bitmap scan");
            reader.try_bitmap_scan(&scan, &plan.needed)?
        }
        // The rows of the kept entries, re-sorted by `RowId` (`rows_to_batch`) before the
        // executor's own filter, order and limit.
        Scan::OrderedIndex { range, .. } if range.is_empty() => rows_to_batch(plan, Vec::new()),
        Scan::OrderedIndex {
            index,
            range,
            eq,
            keep,
            ..
        } => {
            let batch = if matches!(keep, rizzdb_txn::IndexKeep::All)
                && !plan.query.is_aggregate()
                && !plan.query.order_by.is_empty()
                && let Some(limit) = plan.query.limit
                && let Some(res) = plan.residual.as_ref()
                && let Some((desc, tie)) = ordered_filter_limit_match(plan, index, eq.len())
            {
                let indexes = reader.indexes_of(t);
                let prefilter = crate::plan::bitmap_prefilter_scan(t, &plan.def, &indexes, res);
                let (prefilter_scan, prefilter_exact) = match &prefilter {
                    Some((s, exact)) => (Some(s), *exact),
                    None => (None, false),
                };
                let mut pred = |row: &rizzdb_core::Row| {
                    matches!(
                        crate::sql::binder::eval_table_row_expr(res, &plan.def, row),
                        rizzdb_core::Value::Bool(true)
                    )
                };
                let mut pred_columns = Vec::new();
                res.columns(&mut pred_columns);
                let b = reader.index_range_filter_limit_columns(
                    t,
                    index.id,
                    range,
                    desc,
                    limit,
                    &tie,
                    prefilter_scan,
                    prefilter_exact,
                    &pred_columns,
                    &plan.needed,
                    &mut pred,
                )?;
                ctx.check_cancel()?;
                b
            } else {
                // Read only the needed columns from the storage's projected read.
                reader.index_range_keep_columns(t, index.id, range, keep, &plan.needed)?
            };
            ctx.set_rows_fetched(batch.row_ids.len());
            return Ok(wrap(Input::One(Some(batch))));
        }
        Scan::OrderedIndexIn { ranges, .. } if ranges.is_empty() => rows_to_batch(plan, Vec::new()),
        Scan::OrderedIndexIn {
            index,
            eq_tail,
            ranges,
            keep,
            stop_across_ranges,
            ..
        } => {
            if matches!(keep, rizzdb_txn::IndexKeep::All)
                && !plan.query.is_aggregate()
                && !plan.query.order_by.is_empty()
                && let Some(limit) = plan.query.limit
                && let Some(res) = plan.residual.as_ref()
                && let Some((desc, tie)) =
                    ordered_filter_limit_match(plan, index, 1 + eq_tail.len())
            {
                let indexes = reader.indexes_of(t);
                let prefilter = crate::plan::bitmap_prefilter_scan(t, &plan.def, &indexes, res);
                let (prefilter_scan, prefilter_exact) = match &prefilter {
                    Some((s, exact)) => (Some(s), *exact),
                    None => (None, false),
                };
                let mut pred = |row: &rizzdb_core::Row| {
                    matches!(
                        crate::sql::binder::eval_table_row_expr(res, &plan.def, row),
                        rizzdb_core::Value::Bool(true)
                    )
                };
                let mut pred_columns = Vec::new();
                res.columns(&mut pred_columns);
                let mut combined: Option<Batch> = None;
                // The ranges' batches gathered so far count against the query's pool (the
                // combined batch is charged whole by the caller once complete).
                let mut gathered = ctx.budget_guard();
                let mut total_fetched = 0usize;
                for range in ranges {
                    ctx.check_cancel()?;
                    if range.is_empty() {
                        continue;
                    }
                    let batch = reader.index_range_filter_limit_columns(
                        t,
                        index.id,
                        range,
                        desc,
                        limit,
                        &tie,
                        prefilter_scan,
                        prefilter_exact,
                        &pred_columns,
                        &plan.needed,
                        &mut pred,
                    )?;
                    ctx.check_cancel()?;
                    total_fetched += batch.row_ids.len();
                    if batch.row_ids.is_empty() {
                        continue;
                    }
                    gathered.reserve(crate::budget::batch_bytes(&batch))?;
                    match &mut combined {
                        None => combined = Some(batch),
                        Some(dst) => {
                            let n = batch.row_ids.len();
                            dst.row_ids.extend_from_slice(&batch.row_ids);
                            for (dc, sc) in dst.columns.iter_mut().zip(&batch.columns) {
                                for r in 0..n {
                                    dc.push_from(sc, r);
                                }
                            }
                        }
                    }
                }
                ctx.set_rows_fetched(total_fetched);
                let out = match combined {
                    Some(b) => by_row_id(b),
                    None => rows_to_batch(plan, Vec::new()),
                };
                return Ok(wrap(Input::One(Some(out))));
            } else {
                let limit_total = match keep {
                    rizzdb_txn::IndexKeep::First { n, .. }
                    | rizzdb_txn::IndexKeep::Last { n, .. } => Some(*n),
                    rizzdb_txn::IndexKeep::All => None,
                };
                let mut combined: Option<Batch> = None;
                // The ranges' batches gathered so far count against the query's pool (the
                // combined batch is charged whole by the caller once complete).
                let mut gathered = ctx.budget_guard();
                let mut total_fetched = 0usize;
                for range in ranges {
                    ctx.check_cancel()?;
                    if range.is_empty() {
                        continue;
                    }
                    let range_keep = if *stop_across_ranges && let Some(lim) = limit_total {
                        if total_fetched >= lim {
                            break;
                        }
                        let rem = lim - total_fetched;
                        match keep {
                            rizzdb_txn::IndexKeep::First { tie, .. } => {
                                rizzdb_txn::IndexKeep::First {
                                    n: rem,
                                    tie: tie.clone(),
                                }
                            }
                            rizzdb_txn::IndexKeep::Last { tie, .. } => {
                                rizzdb_txn::IndexKeep::Last {
                                    n: rem,
                                    tie: tie.clone(),
                                }
                            }
                            rizzdb_txn::IndexKeep::All => rizzdb_txn::IndexKeep::All,
                        }
                    } else {
                        keep.clone()
                    };
                    let batch = reader.index_range_keep_columns(
                        t,
                        index.id,
                        range,
                        &range_keep,
                        &plan.needed,
                    )?;
                    ctx.check_cancel()?;
                    total_fetched += batch.row_ids.len();
                    if batch.row_ids.is_empty() {
                        continue;
                    }
                    gathered.reserve(crate::budget::batch_bytes(&batch))?;
                    match &mut combined {
                        None => combined = Some(batch),
                        Some(dst) => {
                            let n = batch.row_ids.len();
                            dst.row_ids.extend_from_slice(&batch.row_ids);
                            for (dc, sc) in dst.columns.iter_mut().zip(&batch.columns) {
                                for r in 0..n {
                                    dc.push_from(sc, r);
                                }
                            }
                        }
                    }
                }
                ctx.set_rows_fetched(total_fetched);
                let out = match combined {
                    Some(b) => by_row_id(b),
                    None => rows_to_batch(plan, Vec::new()),
                };
                return Ok(wrap(Input::One(Some(out))));
            }
        }
        Scan::Empty => rows_to_batch(plan, Vec::new()),
        Scan::IndexExtremes { .. } => {
            return Err(Error::Unsupported {
                message: "IndexExtremes scan is executed directly in run_counted".to_owned(),
            });
        }
        Scan::TableColumns {
            pushdown,
            text_pushdown,
        } => {
            return Ok(wrap(Input::Stream(reader.table_columns_filtered(
                t,
                &plan.needed,
                pushdown,
                text_pushdown,
            )?)));
        }
    }))))
}

/// `sel` stably sorted by the sort keys (output position → `outputs[position]`) with the typed
/// slot comparator; unchanged without keys. Ties keep their order in `sel` (`RowId` order, or
/// group-key order for aggregates).
pub(crate) fn order_rows(
    outputs: &[&Column],
    order_by: &[(usize, Order)],
    mut sel: Vec<usize>,
) -> Vec<usize> {
    if order_by.is_empty() {
        return sel;
    }
    let keys: Vec<(&Column, Order)> = order_by.iter().map(|(p, o)| (outputs[*p], *o)).collect();
    sel.sort_by(|&a, &b| {
        for (col, order) in &keys {
            let o = crate::kernels::cmp_slots_order(col, a, b, *order);
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    });
    sel
}

/// The first `limit` of `rows` (`limit < rows.len()`) in the order of the sort keys, ties
/// by `tie` (a total order of the rows), found by selection instead of a sort of every row.
pub(crate) fn top_rows_by(
    outputs: &[&Column],
    order_by: &[(usize, Order)],
    mut rows: Vec<usize>,
    limit: usize,
    tie: impl Fn(&usize, &usize) -> Ordering,
) -> Vec<usize> {
    if limit == 0 {
        return Vec::new();
    }
    let keys: Vec<(&Column, Order)> = order_by.iter().map(|(p, o)| (outputs[*p], *o)).collect();
    // Many rows for few: with a first key of integers without a NULL, the rows whose key is
    // at least as good as the `limit`-th best are found on the integers alone; the full
    // order is then taken among those.
    if let Some((col, order)) = keys.first()
        && let ColumnVec::Int64(v) = col.data()
        && rows.len() >= 1024
        && rows.len() / 8 >= limit
        && crate::kernels::all_valid(col.validity())
    {
        let desc = order.is_desc();
        let mut firsts: Vec<i64> = rows.iter().map(|r| v[*r]).collect();
        let (_, bound, _) = if desc {
            firsts.select_nth_unstable_by(limit - 1, |a, b| b.cmp(a))
        } else {
            firsts.select_nth_unstable(limit - 1)
        };
        let bound = *bound;
        rows.retain(|r| if desc { v[*r] >= bound } else { v[*r] <= bound });
    }
    let cmp = |x: &usize, y: &usize| {
        for (col, order) in &keys {
            let o = crate::kernels::cmp_slots_order(col, *x, *y, *order);
            if o != Ordering::Equal {
                return o;
            }
        }
        tie(x, y)
    };
    if rows.len() > limit {
        rows.select_nth_unstable_by(limit - 1, cmp);
        rows.truncate(limit);
    }
    rows.sort_unstable_by(cmp);
    rows
}

/// The output batch: `columns[positions[k]]` for every output position `k`, at the rows of
/// `order`. When `order` is the identity over all `len` rows the columns are moved (no copy),
/// otherwise each is gathered once; no batch if `order` is empty.
pub(crate) fn emit(
    mut columns: Vec<Column>,
    len: usize,
    positions: &[usize],
    order: &[usize],
) -> (Option<ResultBatch>, Moves) {
    if order.is_empty() {
        return (None, Moves::default());
    }
    let n = u32::try_from(positions.len()).expect("output columns fit in u32");
    let identity = order.len() == len && order.iter().enumerate().all(|(i, &r)| i == r);
    if identity {
        // SQL queries may project the same input column more than once (`SELECT a, a`).
        // Move each column on its last use and clone on earlier uses so `ResultBatch::new`
        // never receives a drained placeholder column.
        let mut remaining = vec![0usize; columns.len()];
        for &p in positions {
            remaining[p] += 1;
        }
        let mut moved = 0u32;
        let mut gathered = 0u32;
        let out = positions
            .iter()
            .map(|&p| {
                remaining[p] -= 1;
                if remaining[p] == 0 {
                    moved += 1;
                    std::mem::replace(&mut columns[p], Column::empty(DataType::Bool))
                } else {
                    gathered += 1;
                    columns[p].clone()
                }
            })
            .collect();
        (Some(ResultBatch::new(out)), Moves { moved, gathered })
    } else {
        let out = positions
            .iter()
            .map(|&p| columns[p].gather(order))
            .collect();
        (
            Some(ResultBatch::new(out)),
            Moves {
                moved: 0,
                gathered: n,
            },
        )
    }
}

/// A non-aggregate query's output: the selected rows `sel` of the scan batch, ordered, limited,
/// then moved or gathered per output column. No `Value` and no `Vec` per output row.
pub(crate) fn project(
    batch: Batch,
    layout: &Layout<'_>,
    q: &BoundQuery,
    sel: Vec<usize>,
) -> (Option<ResultBatch>, Moves) {
    let positions: Vec<usize> = q.select.iter().map(|c| layout.position(*c)).collect();
    let mut order = {
        let outputs: Vec<&Column> = positions.iter().map(|&p| &batch.columns[p]).collect();
        order_rows(&outputs, &q.order_by, sel)
    };
    if let Some(n) = q.limit {
        order.truncate(n);
    }
    let len = batch.len();
    emit(batch.columns, len, &positions, &order)
}

/// Aggregates the selected rows of one batch ([`Aggregator`]).
fn aggregate(
    q: &BoundQuery,
    layout: &Layout<'_>,
    batch: &Batch,
    rows: &[usize],
    ctx: &ExecCtx,
) -> Result<(Option<ResultBatch>, Moves)> {
    let mut a = Aggregator::new_with_ctx(q, ctx.clone());
    a.fold(layout, batch, rows);
    a.finish()
}

/// Appends the rows `sel` of `batch` to `out`.
pub(crate) fn append_selected(out: &mut Batch, batch: &Batch, sel: &[usize]) {
    for &r in sel {
        out.row_ids.push(batch.row_ids[r]);
        for (col, src) in out.columns.iter_mut().zip(&batch.columns) {
            col.push_from(src, r);
        }
    }
}

/// Drains a pull-based [`Operator`] into its emitted [`ResultBatch`]es, moves and batch count.
fn drain_operator(
    op: &mut impl Operator,
    ctx: &ExecCtx,
) -> Result<(Vec<ResultBatch>, Moves, usize)> {
    let mut out = Vec::new();
    while let Some(batch) = op.next_batch()? {
        // Collected output counts against the query memory pool.
        ctx.charge_result(&batch);
        ctx.check()?;
        out.push(batch);
    }
    Ok((out, op.moves(), op.batches_consumed()))
}

/// Runs a plan to a result set, with how its output columns were built. The plan must have been
/// made under `reader`'s definition of its table ([`run`] checks a retained plan;
/// [`execute_traced`] plans under the same snapshot).
fn run_counted(
    reader: &impl Reader,
    plan: &Plan,
    ctx: &ExecCtx,
) -> Result<(ResultSet, Moves, usize)> {
    ctx.set_rows_fetched(0);
    ctx.check_cancel()?;
    if let Scan::IndexExtremes { sources } = &plan.scan {
        let _t = profile::timer(Phase::Aggregate);
        let q = &plan.query;
        if q.limit == Some(0) {
            return Ok((
                ResultSet::new(q.output.clone(), Vec::new()),
                Moves::default(),
                0,
            ));
        }
        let mut columns = Vec::with_capacity(sources.len());
        for (source, (_, ty)) in sources.iter().zip(&q.output) {
            ctx.check_cancel()?;
            let val = match source {
                ExtremeSource::Pk { range, max, slot } => reader
                    .pk_extreme(plan.table, range, *max)?
                    .map_or(Value::Null, |mut vals| vals.swap_remove(*slot)),
                ExtremeSource::OrderedIndex {
                    index,
                    range,
                    reverse,
                    slot,
                } => reader
                    .index_extreme(index.id, range, *reverse)?
                    .map_or(Value::Null, |mut vals| vals.swap_remove(*slot)),
            };
            let mut col = Column::with_capacity(*ty, 1);
            col.push(&val);
            columns.push(col);
        }
        let batch = ResultBatch::new(columns);
        let moved = u32::try_from(q.output.len()).unwrap_or(u32::MAX);
        return Ok((
            ResultSet::new(q.output.clone(), vec![batch]),
            Moves { moved, gathered: 0 },
            1,
        ));
    }
    let q = &plan.query;
    // Fast path for ungrouped `COUNT(*)` over an answered `OrderedIndex` / `OrderedIndexIn`
    // range: counts visible entries directly in one merged cursor pass without materializing
    // `RowId`s or running the row aggregator.
    if q.is_aggregate()
        && q.group_by.is_empty()
        && plan.residual.is_none()
        && !q.aggs.is_empty()
        && q.aggs
            .iter()
            .all(|a| matches!(a.func, crate::AggFunc::Count) && a.column.is_none())
    {
        let counted = match &plan.scan {
            Scan::OrderedIndex {
                index,
                range,
                keep: rizzdb_txn::IndexKeep::All,
                ..
            } => Some(if range.is_empty() {
                0u64
            } else {
                reader.index_range_count(index.id, range)?
            }),
            Scan::OrderedIndexIn {
                index,
                ranges,
                keep: rizzdb_txn::IndexKeep::All,
                ..
            } => {
                let mut total = 0u64;
                for r in ranges {
                    ctx.check_cancel()?;
                    if !r.is_empty() {
                        total = total.saturating_add(reader.index_range_count(index.id, r)?);
                    }
                }
                Some(total)
            }
            _ => None,
        };
        if let Some(count) = counted {
            let _t = profile::timer(Phase::Aggregate);
            if q.limit == Some(0) {
                return Ok((
                    ResultSet::new(q.output.clone(), Vec::new()),
                    Moves::default(),
                    0,
                ));
            }
            let val = Value::Int64(i64::try_from(count).unwrap_or(i64::MAX));
            let mut columns = Vec::with_capacity(q.output.len());
            for (_, ty) in &q.output {
                let mut col = Column::with_capacity(*ty, 1);
                col.push(&val);
                columns.push(col);
            }
            let batch = ResultBatch::new(columns);
            let moved = u32::try_from(q.output.len()).unwrap_or(u32::MAX);
            return Ok((
                ResultSet::new(q.output.clone(), vec![batch]),
                Moves { moved, gathered: 0 },
                1,
            ));
        }
    }
    let layout = Layout(&plan.needed);
    let mut input = scan(reader, plan, ctx)?;
    // A scan batch held whole counts against the query memory pool.
    if let Some(batch) = input.one_batch() {
        ctx.charge_batch(batch);
        ctx.check()?;
    }
    let (out_batches, moves, batches) = if q.is_aggregate() {
        let _t = profile::timer(Phase::Aggregate);
        if !input.is_stream() {
            match input.next_batch()? {
                Some(batch) => {
                    profile::count(Counter::AggregateRows, batch.len() as u64);
                    let (out, moves) = if plan.residual.is_some() {
                        let sel = select(plan.residual.as_ref(), &batch, &layout)?;
                        aggregate(q, &layout, &batch, &sel, ctx)?
                    } else {
                        let mut a = Aggregator::new_with_ctx(q, ctx.clone());
                        a.fold_all(&layout, &batch);
                        a.finish()?
                    };
                    (out.into_iter().collect(), moves, 1)
                }
                None => (Vec::new(), Moves::default(), 1),
            }
        } else {
            let mut a = Aggregator::new_with_ctx(q, ctx.clone());
            let mut batches = 0;
            while let Some(batch) = input.next_batch()? {
                batches += 1;
                profile::count(Counter::AggregateRows, batch.len() as u64);
                if plan.residual.is_some() {
                    let sel = select(plan.residual.as_ref(), &batch, &layout)?;
                    a.fold(&layout, &batch, &sel);
                } else {
                    a.fold_all(&layout, &batch);
                }
                ctx.check()?;
            }
            let (out, moves) = a.finish()?;
            (out.into_iter().collect(), moves, batches.max(1))
        }
    } else if q.order_by.is_empty() {
        let mut op =
            CooperativeOp::new(FilterProjectOp::new(input, plan, ctx.clone()), ctx.clone());
        drain_operator(&mut op, ctx)?
    } else if let Some(k) = q.limit.filter(|&k| k > 0 && k <= TOP_K_MAX_LIMIT)
        && input.is_stream()
    {
        let mut op = CooperativeOp::new(TopKOp::new(input, plan, k, ctx.clone()), ctx.clone());
        drain_operator(&mut op, ctx)?
    } else {
        let mut op = CooperativeOp::new(SortOp::new(input, plan, ctx.clone()), ctx.clone());
        drain_operator(&mut op, ctx)?
    };
    let mut out_cols = q.output.clone();
    if let Some(first) = out_batches.first() {
        for ((_, dt), col) in out_cols.iter_mut().zip(first.columns()) {
            *dt = col.data_type();
        }
    }
    Ok((ResultSet::new(out_cols, out_batches), moves, batches))
}

/// Runs a plain plan (no aggregate, no order) one output batch at a time
/// into `sink`, holding one scan batch alive (a hash join's streamed probe side). Checks the
/// plan's definition like [`run`].
pub(crate) fn run_each(
    reader: &impl Reader,
    plan: &Plan,
    mut sink: impl FnMut(ResultBatch) -> Result<()>,
) -> Result<()> {
    let ctx = ExecCtx::current();
    run_each_with_ctx(reader, plan, &ctx, &mut sink)
}

/// Like [`run_each`], using an explicit [`ExecCtx`].
pub(crate) fn run_each_with_ctx(
    reader: &impl Reader,
    plan: &Plan,
    ctx: &ExecCtx,
    sink: &mut impl FnMut(ResultBatch) -> Result<()>,
) -> Result<()> {
    if reader.table_def(plan.table)? != plan.def {
        return Err(Error::SchemaChanged { table: plan.table });
    }
    debug_assert!(!plan.query.is_aggregate() && plan.query.order_by.is_empty());
    let input = scan(reader, plan, ctx)?;
    if let Some(batch) = input.one_batch() {
        ctx.charge_batch(batch);
        ctx.check()?;
    }
    let mut op = CooperativeOp::new(FilterProjectOp::new(input, plan, ctx.clone()), ctx.clone());
    while let Some(batch) = op.next_batch()? {
        if !batch.is_empty() {
            sink(batch)?;
        }
        ctx.check()?;
    }
    Ok(())
}

/// Runs `plan`'s scan and residual predicate, collecting only matching `RowId`s without
/// materializing projected output columns.
pub(crate) fn matching_row_ids(reader: &impl Reader, plan: &Plan) -> Result<Vec<RowId>> {
    let ctx = ExecCtx::current();
    if reader.table_def(plan.table)? != plan.def {
        return Err(Error::SchemaChanged { table: plan.table });
    }
    let layout = Layout(&plan.needed);
    let mut out = Vec::new();
    let mut out_guard = ctx.budget_guard();
    let mut consume = |batch: Batch| -> Result<()> {
        if batch.row_ids.is_empty() {
            return Ok(());
        }
        let added = if plan.residual.is_some() {
            let sel = select(plan.residual.as_ref(), &batch, &layout)?;
            let n = sel.len();
            out.try_reserve_budgeted(n, &mut out_guard)?;
            for i in sel {
                out.push(batch.row_ids[i]);
            }
            n
        } else {
            out.try_reserve_budgeted(batch.row_ids.len(), &mut out_guard)?;
            out.extend_from_slice(&batch.row_ids);
            batch.row_ids.len()
        };
        if added == 0 {
            ctx.check()?;
        }
        Ok(())
    };
    let mut input = scan(reader, plan, &ctx)?;
    if let Some(batch) = input.one_batch() {
        ctx.charge_batch(batch);
        ctx.check()?;
    }
    while let Some(batch) = input.next_batch()? {
        consume(batch)?;
    }
    Ok(out)
}

/// Runs a plan to a result set (columnar; one batch per non-empty result today, not
/// guaranteed). A plan whose table's definition at `reader`'s snapshot differs from the one
/// it was made under (a column added, dropped or renamed since) returns `SchemaChanged`: its
/// column ids and types are bound to that definition; plan again.
pub fn run(reader: &impl Reader, plan: &Plan) -> Result<ResultSet> {
    let ctx = ExecCtx::current();
    run_with_ctx(reader, plan, &ctx)
}

/// Like [`run`], executing under an explicit [`ExecCtx`].
pub fn run_with_ctx(reader: &impl Reader, plan: &Plan, ctx: &ExecCtx) -> Result<ResultSet> {
    ctx.enter(|| {
        if reader.table_def(plan.table)? != plan.def {
            return Err(Error::SchemaChanged { table: plan.table });
        }
        run_counted(reader, plan, ctx).map(|(r, _, _)| r)
    })
}

/// Plans and runs a query; automatic selection falls back to the row store on `NotCovered`.
pub fn execute_traced(reader: &impl Reader, query: &Query) -> Result<(ResultSet, Trace)> {
    let ctx = ExecCtx::current();
    execute_traced_with_ctx(reader, query, &ctx)
}

/// Like [`execute_traced`], executing under an explicit [`ExecCtx`].
pub fn execute_traced_with_ctx(
    reader: &impl Reader,
    query: &Query,
    ctx: &ExecCtx,
) -> Result<(ResultSet, Trace)> {
    ctx.enter(|| {
        let plan = profile::timed(Phase::Plan, || plan(reader, query))?;
        let path = plan.scan.path();
        let trace = |path, fallback, m: Moves, batches, rows_fetched| Trace {
            path,
            fallback,
            moved_columns: m.moved,
            gathered_columns: m.gathered,
            batches,
            rows_fetched,
        };
        match run_counted(reader, &plan, ctx) {
            Err(Error::NotCovered { .. }) if !plan.forced && path != AccessPath::Row => {
                // The fallback's own path: the row store, or a column table's table-columns scan.
                let fallback = plan.on_rows()?;
                let (result, moves, batches) = run_counted(reader, &fallback, ctx)?;
                Ok((
                    result,
                    trace(
                        fallback.scan.path(),
                        true,
                        moves,
                        batches,
                        ctx.rows_fetched(),
                    ),
                ))
            }
            other => other.map(|(r, moves, batches)| {
                (r, trace(path, false, moves, batches, ctx.rows_fetched()))
            }),
        }
    })
}

/// Plans and runs a query. Invariant 1: every access path returns the same logical result
/// (`ResultSet` equality, ADR-0021: batch boundaries and text's physical form do not count).
pub fn execute(reader: &impl Reader, query: &Query) -> Result<ResultSet> {
    execute_traced(reader, query).map(|(r, _)| r)
}

/// Plans and runs a query under an explicit [`ExecCtx`].
pub fn execute_with_ctx(reader: &impl Reader, query: &Query, ctx: &ExecCtx) -> Result<ResultSet> {
    execute_traced_with_ctx(reader, query, ctx).map(|(r, _)| r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{avg, count_star, max, sum};
    use rizzdb_core::{ColumnDef, ColumnId, Dict, TableDef, TableId, Value};
    use std::sync::Arc;

    fn table() -> TableDef {
        let c = |name: &str, data_type, nullable| ColumnDef {
            name: name.to_owned(),
            data_type,
            nullable,
        };
        TableDef {
            id: TableId::ZERO,
            name: "t".to_owned(),
            columns: vec![
                c("id", DataType::Int64, false),
                c("cat", DataType::Text, true),
                c("f", DataType::Float64, true),
            ],
            primary_key: vec![ColumnId::ZERO],
            storage: Default::default(),
            evolution: Default::default(),
            constraints: Default::default(),
        }
    }

    /// Scan batch of `needed` columns: ids 0..8, `cat` as `Dict` with an extra and NULLs, `f`
    /// = i / 2 except NULL in row 3 (the only `zz` row, so group `zz` has no non-NULL `f`).
    fn scan_batch(needed: &[ColumnId]) -> Batch {
        let cats = [
            Some("b"),
            None,
            Some("a"),
            Some("zz"),
            Some("b"),
            None,
            Some("a"),
            Some("c"),
        ];
        let dict: Arc<[Arc<str>]> = vec![Arc::from("a"), Arc::from("b"), Arc::from("c")].into();
        let columns = needed
            .iter()
            .map(|c| match c.index() {
                0 => {
                    let mut col = Column::empty(DataType::Int64);
                    (0..8).for_each(|i| col.push(&Value::Int64(10 - i)));
                    col
                }
                1 => {
                    let mut col = Column::new(ColumnVec::Dict(Dict::new(dict.clone())), Vec::new());
                    cats.iter()
                        .for_each(|s| col.push(&s.map_or(Value::Null, Value::text)));
                    col
                }
                _ => {
                    let mut col = Column::empty(DataType::Float64);
                    #[allow(clippy::cast_precision_loss)]
                    (0..8).for_each(|i| {
                        col.push(&if i == 3 {
                            Value::Null
                        } else {
                            Value::float(i as f64 / 2.0)
                        });
                    });
                    col
                }
            })
            .collect();
        Batch {
            row_ids: (0..8).map(RowId::new).collect(),
            columns,
        }
    }

    /// Grouping by a text key gives the same result whatever form its batches have: plain
    /// text in one batch, or dictionary codes cut into batches of one dictionary, of another
    /// dictionary, with strings outside the dictionary, with NULL keys.
    #[test]
    fn dictionary_batches_group_as_text() {
        use rand::{RngExt, SeedableRng};
        let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(rizzdb_seed::env_seed().unwrap_or(11));
        let q = Query::table("t")
            .group_by(["cat"])
            .agg(count_star())
            .agg(sum("f"))
            .agg(max("id"))
            .agg(avg("id"));
        let b = q.bind(&table()).unwrap();
        let needed = b.needed_columns();
        let layout = Layout(&needed);
        let dicts: Vec<Arc<[Arc<str>]>> = vec![
            (0..6).map(|i| Arc::from(format!("k{i}"))).collect(),
            (3..12).map(|i| Arc::from(format!("k{i:02}"))).collect(),
            Vec::new().into(),
        ];
        for _ in 0..200 {
            let n = rng.random_range(0..60usize);
            let cats: Vec<Value> = (0..n)
                .map(|_| match rng.random_range(0..10) {
                    0 => Value::Null,
                    1..=5 => Value::text(&format!("k{}", rng.random_range(0..6))),
                    _ => Value::text(&format!("k{:02}", rng.random_range(3..12))),
                })
                .collect();
            // Rows `r` as a batch whose `cat` is plain text, or codes of `dict`.
            let batch = |r: std::ops::Range<usize>, dict: Option<&Arc<[Arc<str>]>>| {
                let columns = needed
                    .iter()
                    .map(|c| {
                        let mut col = match (c.index(), dict) {
                            (1, Some(d)) => {
                                Column::new(ColumnVec::Dict(Dict::new(d.clone())), Vec::new())
                            }
                            (i, _) => Column::empty(table().columns[i].data_type),
                        };
                        for i in r.clone() {
                            #[allow(clippy::cast_precision_loss)]
                            col.push(&match c.index() {
                                0 => Value::Int64(i64::try_from(i * 7 % 13).unwrap()),
                                1 => cats[i].clone(),
                                _ if i % 5 == 0 => Value::Null,
                                _ => Value::float(i as f64 / 4.0),
                            });
                        }
                        col
                    })
                    .collect();
                Batch {
                    row_ids: r.map(|i| RowId::new(i as u64)).collect(),
                    columns,
                }
            };
            let mut plain = Aggregator::new(&b);
            plain.fold_all(&layout, &batch(0..n, None));
            let want = plain.finish().unwrap().0;
            let mut coded = Aggregator::new(&b);
            let mut from = 0;
            while from < n {
                let to = (from + rng.random_range(1..20)).min(n);
                // Mostly the same dictionary in a row, as a scan of one row group gives.
                let dict =
                    &dicts[usize::from(rng.random_bool(0.3)) + usize::from(rng.random_bool(0.1))];
                let part = batch(from..to, rng.random_bool(0.9).then_some(dict));
                if rng.random_bool(0.5) {
                    coded.fold_all(&layout, &part);
                } else {
                    let rows: Vec<usize> = (0..part.len()).collect();
                    coded.fold(&layout, &part, &rows);
                }
                from = to;
            }
            let got = coded.finish().unwrap().0;
            let rows = |out: Option<ResultBatch>| {
                ResultSet::new(b.output.clone(), out.into_iter().collect()).to_rows()
            };
            assert_eq!(rows(got), rows(want), "{cats:?}");
        }
    }

    fn int_ptr(col: &Column) -> *const i64 {
        match col.data() {
            ColumnVec::Int64(v) => v.as_ptr(),
            _ => panic!("not Int64"),
        }
    }

    /// Runs `project` or `aggregate` on the test batch with the selection `sel` (all rows if
    /// `None`); returns the output, the expected permutation's gather, and the moves.
    fn run_on(q: &Query, sel: Option<Vec<usize>>) -> (ResultSet, Moves, Batch) {
        let b = q.bind(&table()).unwrap();
        let needed = b.needed_columns();
        let layout = Layout(&needed);
        let batch = scan_batch(&needed);
        let copy = batch.clone();
        let sel = sel.unwrap_or_else(|| (0..batch.len()).collect());
        let (out, moves) = if b.is_aggregate() {
            aggregate(&b, &layout, &batch, &sel, &ExecCtx::unbounded()).unwrap()
        } else {
            project(batch, &layout, &b, sel)
        };
        (
            ResultSet::new(b.output.clone(), out.into_iter().collect()),
            moves,
            copy,
        )
    }

    /// U5: the identity selection without ORDER BY/LIMIT moves the scan's columns (same
    /// buffer); a filter, ORDER BY or LIMIT gathers the expected permutation.
    #[test]
    fn project_moves_or_gathers() {
        let q = Query::table("t").select(["id", "cat"]);
        let b = q.bind(&table()).unwrap();
        let needed = b.needed_columns();
        let batch = scan_batch(&needed);
        let before = int_ptr(&batch.columns[0]);
        let (out, moves) = project(batch, &Layout(&needed), &b, (0..8).collect());
        let out = out.unwrap();
        assert_eq!(int_ptr(out.column(0)), before, "moved, not copied");
        assert!(matches!(out.column(1).data(), ColumnVec::Dict(_)));
        assert_eq!(
            moves,
            Moves {
                moved: 2,
                gathered: 0
            }
        );

        let gathered = |batch: &Batch, cols: &[usize], perm: &[usize]| {
            let columns = cols
                .iter()
                .map(|&c| batch.columns[c].gather(perm))
                .collect();
            ResultSet::new(
                Query::table("t")
                    .select(["id", "cat"])
                    .bind(&table())
                    .unwrap()
                    .output,
                vec![ResultBatch::new(columns)],
            )
        };
        let gather_moves = Moves {
            moved: 0,
            gathered: 2,
        };
        // A filter's selection.
        let (r, m, batch) = run_on(&q, Some(vec![1, 3, 6]));
        assert_eq!(r, gathered(&batch, &[0, 1], &[1, 3, 6]));
        assert_eq!(m, gather_moves);
        // ORDER BY cat (Dict with an extra and NULLs; stable ties), then LIMIT.
        let ordered = q.clone().order_by("cat", Order::Asc);
        let (r, m, batch) = run_on(&ordered, None);
        assert_eq!(r, gathered(&batch, &[0, 1], &[1, 5, 2, 6, 0, 4, 7, 3]));
        assert_eq!(m, gather_moves);
        let (r, _, batch) = run_on(&ordered.clone().limit(3), None);
        assert_eq!(r, gathered(&batch, &[0, 1], &[1, 5, 2]));
        let desc = q.clone().order_by("cat", Order::Desc).limit(2);
        let (r, _, batch) = run_on(&desc, None);
        assert_eq!(r, gathered(&batch, &[0, 1], &[3, 7]));
        // LIMIT alone keeps a prefix: not the identity over all rows, so gathered.
        let (r, m, batch) = run_on(&q.clone().limit(5), None);
        assert_eq!(r, gathered(&batch, &[0, 1], &[0, 1, 2, 3, 4]));
        assert_eq!(m, gather_moves);
        // A limit at least the row count is the identity again.
        assert_eq!(run_on(&q.clone().limit(8), None).1.moved, 2);
        // Nothing selected: no batch, no columns counted.
        let (r, m, _) = run_on(&q, Some(Vec::new()));
        assert!(r.is_empty());
        assert_eq!(m, Moves::default());
    }

    /// Aggregate output columns: moved for the identity group permutation, else gathered.
    #[test]
    fn aggregate_output_moves_or_gathers() {
        let total = Query::table("t").agg(count_star()).agg(sum("f"));
        let (r, m, _) = run_on(&total, None);
        assert_eq!(r.to_rows(), vec![vec![Value::Int64(8), Value::float(12.5)]]);
        assert_eq!(
            m,
            Moves {
                moved: 2,
                gathered: 0
            }
        );
        // Groups first seen as b, NULL, a, zz, c; key order NULL, a, b, c, zz.
        let by_cat = Query::table("t").group_by(["cat"]).agg(max("id"));
        let (r, m, _) = run_on(&by_cat, None);
        assert_eq!(
            r.to_rows(),
            vec![
                vec![Value::Null, Value::Int64(9)],
                vec![Value::text("a"), Value::Int64(8)],
                vec![Value::text("b"), Value::Int64(10)],
                vec![Value::text("c"), Value::Int64(3)],
                vec![Value::text("zz"), Value::Int64(7)],
            ]
        );
        assert_eq!(
            m,
            Moves {
                moved: 0,
                gathered: 2
            }
        );
        let top = by_cat.order_by("max(id)", Order::Desc).limit(2);
        assert_eq!(
            run_on(&top, None).0.to_rows(),
            vec![
                vec![Value::text("b"), Value::Int64(10)],
                vec![Value::Null, Value::Int64(9)],
            ]
        );
        // A group whose `f` values are all NULL (`zz`): SUM and AVG are NULL and sort first
        // ascending, last descending, like any NULL (ADR-0010).
        let cat = |s: Option<&str>| s.map_or(Value::Null, Value::text);
        for (agg, name, asc) in [
            (
                sum("f"),
                "sum(f)",
                [
                    (Some("zz"), None),
                    (Some("b"), Some(2.0)),
                    (None, Some(3.0)),
                    (Some("c"), Some(3.5)),
                    (Some("a"), Some(4.0)),
                ],
            ),
            (
                avg("f"),
                "avg(f)",
                [
                    (Some("zz"), None),
                    (Some("b"), Some(1.0)),
                    (None, Some(1.5)),
                    (Some("a"), Some(2.0)),
                    (Some("c"), Some(3.5)),
                ],
            ),
        ] {
            let expected: Vec<Vec<Value>> = asc
                .iter()
                .map(|(c, f)| vec![cat(*c), f.map_or(Value::Null, Value::float)])
                .collect();
            let q = Query::table("t").group_by(["cat"]).agg(agg);
            let (r, _, _) = run_on(&q.clone().order_by(name, Order::Asc), None);
            assert_eq!(r.to_rows(), expected, "{name} asc");
            let (r, _, _) = run_on(&q.order_by(name, Order::Desc), None);
            let mut desc = expected;
            desc.reverse();
            assert_eq!(r.to_rows(), desc, "{name} desc");
        }
        // GROUP BY over no rows: no batch.
        let (r, m, _) = run_on(
            &Query::table("t").group_by(["cat"]).agg(count_star()),
            Some(vec![]),
        );
        assert!(r.is_empty());
        assert_eq!(m, Moves::default());
    }
}
