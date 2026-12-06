//! Execution (Phase 6 spec, "Scans", "Operators"; Phase 12 spec, "Algorithms"): scan to a
//! `Batch` in `RowId` order, filter to a selection vector, aggregate or project, then sort a
//! permutation, limit it and move or gather the output columns (ADR-0021).

use std::cmp::Ordering;

use crate::{AccessPath, AggFunc, BoundQuery, Order, Query, ResultSet};
use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::{
    Batch, Column, ColumnId, ColumnVec, DataType, Error, F64, PhysicalType, Result, ResultBatch,
    Row, RowId, Value,
};

use crate::distinct::Distinct;
use crate::kernels::{
    Extremes, Kernel, Layout, SlotTotals, Step, Sums, accumulate, cmp_slots, select,
};
use crate::operators::{FilterProjectOp, Operator, SortOp, TOP_K_MAX_LIMIT, TopKOp};
use crate::plan::{Plan, Scan, plan};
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
    /// Scan batches consumed (Phase 21: a streamed scan's batches; 1 for a one-batch scan).
    pub batches: usize,
    /// Phase 23: rows an ordered-index read materialized (the kept entries' rows; 0 for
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

/// What a scan yields (Phase 21): one batch, or a stream of batches in `RowId` order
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
    let cols = index.ordered_columns();
    let order: Vec<(rizzdb_core::ColumnId, Order)> = plan
        .query
        .order_by
        .iter()
        .map(|(p, o)| (plan.query.select[*p], *o))
        .collect();
    let first = order.first()?.1;
    let j = order.len();
    let tail = cols.get(m..m + j)?;
    if !tail.iter().zip(&order).all(|(c, (o, _))| c == o) {
        return None;
    }
    if order.iter().any(|(_, o)| *o != first) {
        return None;
    }
    if tail
        .iter()
        .any(|c| plan.def.columns[c.index()].data_type == rizzdb_core::DataType::Float64)
    {
        return None;
    }
    Some((first == Order::Desc, m..m + j))
}

/// Runs the plan's scan: rows of the needed columns in `RowId` order, overlay applied.
fn scan<'r, R: Reader>(reader: &'r R, plan: &'r Plan) -> Result<Input<'r>> {
    let t = plan.table;
    Ok(Input::One(Some(match &plan.scan {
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
            Batch { row_ids, columns }
        }
        Scan::RowPoints { keys } => {
            let mut rows: Vec<(RowId, Vec<Value>)> = reader
                .get_many_by_pk_projected(t, keys, &plan.needed)?
                .into_iter()
                .flatten()
                .collect();
            // In `RowId` order, as every scan (float sums depend on the row order).
            rows.sort_by_key(|(id, _)| *id);
            let mut columns: Vec<Column> = plan
                .needed
                .iter()
                .map(|c| Column::with_capacity(plan.def.columns[c.index()].data_type, rows.len()))
                .collect();
            for (_, values) in &rows {
                for (col, v) in columns.iter_mut().zip(values) {
                    col.push(v);
                }
            }
            Batch {
                row_ids: rows.iter().map(|(id, _)| *id).collect(),
                columns,
            }
        }
        Scan::RowRange { range, .. } if range.is_empty() => rows_to_batch(plan, Vec::new()),
        Scan::RowRange { range, .. } => match reader.scan_range_columns(t, range, &plan.needed)? {
            Some(batch) => by_row_id(batch),
            None => rows_to_batch(plan, reader.scan_range(t, range)?),
        },
        Scan::RowFull => return Ok(Input::Stream(reader.rows(t, &plan.needed)?)),
        Scan::Bitmap { .. } if plan.forced => {
            let scan = plan.scan.bitmap_scan(t).expect("a bitmap scan");
            reader.bitmap_scan(&scan, &plan.needed)?
        }
        Scan::Bitmap { .. } => {
            let scan = plan.scan.bitmap_scan(t).expect("a bitmap scan");
            reader.try_bitmap_scan(&scan, &plan.needed)?
        }
        // Phase 23: the rows of the kept entries, re-sorted by `RowId` (`rows_to_batch`) before
        // the executor's own filter, order and limit (spec "Planner" 3).
        Scan::OrderedIndex { range, .. } if range.is_empty() => rows_to_batch(plan, Vec::new()),
        Scan::OrderedIndex {
            index,
            range,
            eq,
            keep,
            ..
        } => {
            let rows = if matches!(keep, rizzdb_txn::IndexKeep::All)
                && !plan.query.is_aggregate()
                && !plan.query.order_by.is_empty()
                && let Some(limit) = plan.query.limit
                && let Some(res) = plan.residual.as_ref()
                && let Some((desc, tie)) = ordered_filter_limit_match(plan, index, eq.len())
            {
                let indexes = reader.indexes_of(t);
                let prefilter = crate::plan::bitmap_prefilter_scan(t, &plan.def, &indexes, res);
                let mut pred = |row: &rizzdb_core::Row| {
                    matches!(
                        crate::sql::binder::eval_table_row_expr(res, &plan.def, row),
                        rizzdb_core::Value::Bool(true)
                    )
                };
                let mut pred_columns = Vec::new();
                res.columns(&mut pred_columns);
                reader.index_range_filter_limit(
                    index.id,
                    range,
                    desc,
                    limit,
                    &tie,
                    prefilter.as_ref(),
                    &pred_columns,
                    &mut pred,
                )?
            } else {
                // Phase 61 (ISS-0036): only the needed columns, from the storage's projected read.
                let batch =
                    reader.index_range_keep_columns(t, index.id, range, keep, &plan.needed)?;
                FETCHED.with(|f| f.set(batch.row_ids.len()));
                return Ok(Input::One(Some(batch)));
            };
            FETCHED.with(|f| f.set(rows.len()));
            rows_to_batch(plan, rows)
        }
        Scan::Empty => rows_to_batch(plan, Vec::new()),
        Scan::TableColumns {
            pushdown,
            text_pushdown,
        } => {
            return Ok(Input::Stream(reader.table_columns_filtered(
                t,
                &plan.needed,
                pushdown,
                text_pushdown,
            )?));
        }
    })))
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
            let o = cmp_slots(col, a, b);
            let o = if *order == Order::Desc {
                o.reverse()
            } else {
                o
            };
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
        let desc = *order == Order::Desc;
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
            let o = cmp_slots(col, *x, *y);
            let o = if *order == Order::Desc {
                o.reverse()
            } else {
                o
            };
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
        // `positions` has no duplicates (`bind` rejects duplicate output columns).
        let out = positions
            .iter()
            .map(|&p| std::mem::replace(&mut columns[p], Column::empty(DataType::Bool)))
            .collect();
        (
            Some(ResultBatch::new(out)),
            Moves {
                moved: n,
                gathered: 0,
            },
        )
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

/// A typed `Int64` output column; NULL where `validity` is false.
fn int_column(values: Vec<i64>, validity: Vec<bool>) -> Column {
    Column::new(ColumnVec::Int64(values), validity)
}

/// A typed `Float64` output column; NULL where `validity` is false.
fn float_column(values: impl Iterator<Item = f64>, validity: Vec<bool>) -> Column {
    Column::new(ColumnVec::Float64(values.map(F64::new).collect()), validity)
}

/// A dictionary column's entries (`Dict::dict`).
type DictEntries = std::sync::Arc<[std::sync::Arc<str>]>;

/// A dictionary's codes as key texts: per code seen in a valid row, its part of a key's hash
/// and its one string ([`Aggregator::strings`]).
#[derive(Clone)]
struct CodeTexts {
    dict: DictEntries,
    hashes: Vec<u64>,
    strings: Vec<Option<std::sync::Arc<str>>>,
}

/// Maximum flat table size for dense group-ID lookup caches (`<= 256 KiB` of `u32`s).
const DENSE_GROUP_MAX: usize = 65_536;

/// Dense direct-indexed group cache for one `I64` key column (when `Kernel` does not apply,
/// such as grouped `MIN`/`MAX` or `Float64` `SUM`/`AVG`).
struct DenseIntGroups {
    base: i64,
    groups: Vec<u32>,
}

/// Dense 2D direct-indexed group cache for a `(I64, Dict)` or `(Dict, I64)` key pair.
struct DensePairGroups {
    base: i64,
    int_span: usize,
    dict: DictEntries,
    groups: Vec<u32>,
}

/// Dense 2D direct-indexed group cache for an `(I64, I64)` key pair.
struct DenseIntPairGroups {
    base0: i64,
    span0: usize,
    base1: i64,
    span1: usize,
    groups: Vec<u32>,
}

/// The state of an aggregation folded batch by batch (Phase 21 spec, "Executor"): per group
/// (keyed by its `GROUP BY` values; one group without `GROUP BY`) the row count, per aggregate
/// the typed sums and the running `MIN`/`MAX`. Folding the batches of a scan in order equals
/// aggregating their concatenation in one batch: sums add in row order, and the running
/// extremes keep the first minimum and the last maximum, as `Iterator::min`/`max` do.
pub(crate) struct Aggregator<'q> {
    q: &'q BoundQuery,
    /// The groups by the hash of their keys ([`crate::kernels::key_hash`]). Group indexes
    /// are in first-seen order.
    table: crate::kernels::GroupTable,
    /// One string for each text a key column of dictionary codes has given
    /// ([`Aggregator::groups_by_hash`]): keys pushed from there hold these, so a row's key
    /// and a group's are one text when they are one pointer, without reading the text.
    strings: std::collections::HashSet<
        std::sync::Arc<str>,
        std::hash::BuildHasherDefault<crate::kernels::FxHasher>,
    >,
    /// Per key column, what `groups_by_hash` knows of the codes of the last dictionary it
    /// saw there, kept while batches bring that dictionary.
    code_texts: Vec<Option<CodeTexts>>,
    /// The last batch grouped on its own held mostly groups of one row: the rows of the
    /// batches after it are looked up in `table` one by one, without the batch's grouping.
    direct: bool,
    /// One dictionary key column: the dictionary of the last batch (sorted and distinct, the
    /// `Dict` invariant) and, per code, its group (`u32::MAX`: not seen yet), so batches of one
    /// dictionary look codes up in an array.
    dict_groups: Option<(DictEntries, Vec<u32>)>,
    /// One `I64` key column dense lookup cache (for queries that do not use `Kernel`).
    int_groups: Option<DenseIntGroups>,
    /// Two-key `(I64, Dict)` / `(Dict, I64)` dense 2D lookup cache.
    pair_groups: Option<DensePairGroups>,
    /// Two-key `(I64, I64)` dense 2D lookup cache.
    int_pair_groups: Option<DenseIntPairGroups>,
    /// Reusable per-batch group-index scratch buffer to avoid per-batch allocation.
    group_buf: Vec<u32>,
    /// Per `GROUP BY` column, the groups' keys (a slot per group, the output's type).
    keys: Vec<Column>,
    counts: Vec<usize>,
    /// Per aggregate, per group (`COUNT(col)`, `SUM`, `AVG`).
    sums: Vec<Vec<Sums>>,
    /// Per aggregate, per group (`MIN`, `MAX`, typed per input column).
    extremes: Vec<Extremes>,
    /// Per aggregate: the values a `DISTINCT` one has seen (empty for another).
    distinct: Vec<Distinct>,
    /// Phase 25a item A9: the typed kernel, when the query's shape allows it (no key or one
    /// `I64` key; only `COUNT`, and `SUM`/`AVG` of `I64` inputs), merged at `finish`.
    kernel: Option<Kernel>,
    /// The aggregates the kernel sums (`SUM`, `AVG`), in kernel order.
    summed: Vec<usize>,
    /// The kernel's columns, fixed per query (review of A9's cost: no per-batch setup): the
    /// summed inputs in kernel order, and every aggregated column once (its NULL check).
    summed_columns: Vec<ColumnId>,
    counted_columns: Vec<ColumnId>,
    /// Phase 68 (ISS-0040): the kernel's shape for keys beyond its span ([`SparseGroups`]).
    sparse: SparseGroups,
}

/// Multiplicative mix hash of one `i64` key for [`SparseGroups`].
#[inline]
fn sparse_hash(key: i64) -> usize {
    let mut h = key as u64;
    h ^= h >> 32;
    h = h.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= h >> 32;
    #[allow(clippy::cast_possible_truncation)]
    let out = h as usize;
    out
}

/// 16-byte single-cache-line group entry for `COUNT`-only sparse integer `GROUP BY`
/// (`rows == 0` marks an empty slot).
#[derive(Clone, Copy, Default)]
struct SparseSlot0 {
    key: i64,
    rows: u64,
}

/// 32-byte single-cache-line group entry for 1-sum sparse integer `GROUP BY`
/// (`rows == 0` marks an empty slot; two entries share one 64-byte cache line).
#[derive(Clone, Copy, Default)]
struct SparseSlot1 {
    key: i64,
    rows: u64,
    sum: i128,
}

/// Typed groups for one `I64` key whose values span more than the kernel's dense window
/// ([`MAX_SPAN`]). For 0 or 1 summed columns, key, row count, and exact `i128` sum live
/// together in one 16- or 32-byte flat open-addressing slot (`rows == 0` empty sentinel) so
/// each input row touches a single cache line with 64-ahead prefetch.
#[derive(Default)]
enum SparseGroups {
    #[default]
    Empty,
    Zero {
        slots: Vec<SparseSlot0>,
        len: usize,
    },
    One {
        slots: Vec<SparseSlot1>,
        len: usize,
    },
    Many {
        slot_of: std::collections::HashMap<i64, u32, std::hash::BuildHasherDefault<KeyHasher>>,
        keys: Vec<i64>,
        rows: Vec<u64>,
        sums: Vec<Vec<i128>>,
    },
}

/// A multiplicative hash of one `i64` key (`SparseGroups::Many`; order is never read).
#[derive(Default)]
struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0 ^ u64::from(*b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_i64(&mut self, v: i64) {
        self.0 = (v as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

impl SparseGroups {
    fn grow_zero(slots: &mut Vec<SparseSlot0>) {
        let cap = (slots.len() * 2).max(1024);
        let mask = cap - 1;
        let mut next = vec![SparseSlot0::default(); cap];
        for s in slots.iter() {
            if s.rows == 0 {
                continue;
            }
            let mut idx = sparse_hash(s.key) & mask;
            while next[idx].rows != 0 {
                idx = (idx + 1) & mask;
            }
            next[idx] = *s;
        }
        *slots = next;
    }

    fn grow_one(slots: &mut Vec<SparseSlot1>) {
        let cap = (slots.len() * 2).max(1024);
        let mask = cap - 1;
        let mut next = vec![SparseSlot1::default(); cap];
        for s in slots.iter() {
            if s.rows == 0 {
                continue;
            }
            let mut idx = sparse_hash(s.key) & mask;
            while next[idx].rows != 0 {
                idx = (idx + 1) & mask;
            }
            next[idx] = *s;
        }
        *slots = next;
    }

    fn merge_zero(slots: &mut Vec<SparseSlot0>, len: &mut usize, key: i64, rows: u64) {
        if (*len + 1) * 2 >= slots.len() {
            Self::grow_zero(slots);
        }
        let mask = slots.len() - 1;
        let mut idx = sparse_hash(key) & mask;
        loop {
            let s = &mut slots[idx];
            if s.rows == 0 {
                s.key = key;
                s.rows = rows;
                *len += 1;
                return;
            }
            if s.key == key {
                s.rows += rows;
                return;
            }
            idx = (idx + 1) & mask;
        }
    }

    fn merge_one(slots: &mut Vec<SparseSlot1>, len: &mut usize, key: i64, rows: u64, sum: i128) {
        if (*len + 1) * 2 >= slots.len() {
            Self::grow_one(slots);
        }
        let mask = slots.len() - 1;
        let mut idx = sparse_hash(key) & mask;
        loop {
            let s = &mut slots[idx];
            if s.rows == 0 {
                s.key = key;
                s.rows = rows;
                s.sum = sum;
                *len += 1;
                return;
            }
            if s.key == key {
                s.rows += rows;
                s.sum += sum;
                return;
            }
            idx = (idx + 1) & mask;
        }
    }

    /// Folds rows `from..` of `keys` and the summed columns `inputs`.
    fn fold(&mut self, keys: &[i64], inputs: &[&[i64]], from: usize) {
        let tail = &keys[from..];
        if tail.is_empty() {
            return;
        }
        if matches!(self, Self::Empty) {
            *self = match inputs.len() {
                0 => Self::Zero {
                    slots: vec![SparseSlot0::default(); 1024],
                    len: 0,
                },
                1 => Self::One {
                    slots: vec![SparseSlot1::default(); 1024],
                    len: 0,
                },
                k => Self::Many {
                    slot_of: Default::default(),
                    keys: Vec::new(),
                    rows: Vec::new(),
                    sums: vec![Vec::new(); k],
                },
            };
        }
        match self {
            Self::Empty => unreachable!(),
            Self::Zero { slots, len } => {
                let mut hashes = [0usize; 64];
                for chunk in tail.chunks(64) {
                    if (*len + chunk.len()) * 2 >= slots.len() {
                        Self::grow_zero(slots);
                    }
                    let mask = slots.len() - 1;
                    for (h, &key) in hashes.iter_mut().zip(chunk) {
                        *h = sparse_hash(key) & mask;
                    }
                    if slots.len() >= 1 << 14 {
                        let mut seen = 0u64;
                        for &h in &hashes[..chunk.len()] {
                            seen ^= slots[h].rows;
                        }
                        std::hint::black_box(seen);
                    }
                    for (&key, &h) in chunk.iter().zip(&hashes[..chunk.len()]) {
                        let mut idx = h;
                        loop {
                            let s = &mut slots[idx];
                            if s.rows == 0 {
                                s.key = key;
                                s.rows = 1;
                                *len += 1;
                                break;
                            }
                            if s.key == key {
                                s.rows += 1;
                                break;
                            }
                            idx = (idx + 1) & mask;
                        }
                    }
                }
            }
            Self::One { slots, len } => {
                let vals = &inputs[0][from..];
                let mut hashes = [0usize; 64];
                for (kchunk, vchunk) in tail.chunks(64).zip(vals.chunks(64)) {
                    if (*len + kchunk.len()) * 2 >= slots.len() {
                        Self::grow_one(slots);
                    }
                    let mask = slots.len() - 1;
                    for (h, &key) in hashes.iter_mut().zip(kchunk) {
                        *h = sparse_hash(key) & mask;
                    }
                    if slots.len() >= 1 << 13 {
                        let mut seen = 0u64;
                        for &h in &hashes[..kchunk.len()] {
                            seen ^= slots[h].rows;
                        }
                        std::hint::black_box(seen);
                    }
                    for ((&key, &val), &h) in kchunk.iter().zip(vchunk).zip(&hashes[..kchunk.len()])
                    {
                        let mut idx = h;
                        loop {
                            let s = &mut slots[idx];
                            if s.rows == 0 {
                                s.key = key;
                                s.rows = 1;
                                s.sum = i128::from(val);
                                *len += 1;
                                break;
                            }
                            if s.key == key {
                                s.rows += 1;
                                s.sum += i128::from(val);
                                break;
                            }
                            idx = (idx + 1) & mask;
                        }
                    }
                }
            }
            Self::Many {
                slot_of,
                keys: gkeys,
                rows,
                sums,
            } => {
                sums.resize_with(inputs.len(), Vec::new);
                for (j, &key) in tail.iter().enumerate() {
                    let next = u32::try_from(gkeys.len()).expect("groups fit in u32");
                    let slot = *slot_of.entry(key).or_insert(next) as usize;
                    if slot == gkeys.len() {
                        gkeys.push(key);
                        rows.push(0);
                        for s in sums.iter_mut() {
                            s.push(0);
                        }
                    }
                    rows[slot] += 1;
                    for (s, v) in sums.iter_mut().zip(inputs) {
                        s[slot] += i128::from(v[from + j]);
                    }
                }
            }
        }
    }

    /// The slots' totals.
    fn totals(self) -> Vec<SlotTotals> {
        match self {
            Self::Empty => Vec::new(),
            Self::Zero { slots, len } => {
                let mut out = Vec::with_capacity(len);
                for s in slots {
                    if s.rows > 0 {
                        out.push(SlotTotals {
                            key: s.key,
                            rows: s.rows,
                            sums: Vec::new(),
                        });
                    }
                }
                out
            }
            Self::One { slots, len } => {
                let mut out = Vec::with_capacity(len);
                for s in slots {
                    if s.rows > 0 {
                        out.push(SlotTotals {
                            key: s.key,
                            rows: s.rows,
                            sums: vec![s.sum],
                        });
                    }
                }
                out
            }
            Self::Many {
                keys, rows, sums, ..
            } => (0..keys.len())
                .map(|slot| SlotTotals {
                    key: keys[slot],
                    rows: rows[slot],
                    sums: sums.iter().map(|s| s[slot]).collect(),
                })
                .collect(),
        }
    }
}

impl<'q> Aggregator<'q> {
    pub(crate) fn new(q: &'q BoundQuery) -> Self {
        let mut a = Self {
            q,
            table: crate::kernels::GroupTable::default(),
            direct: false,
            strings: Default::default(),
            code_texts: vec![None; q.group_by.len()],
            dict_groups: None,
            int_groups: None,
            pair_groups: None,
            int_pair_groups: None,
            group_buf: Vec::new(),
            keys: (0..q.group_by.len())
                .map(|k| Column::empty(q.output[k].1))
                .collect(),
            counts: Vec::new(),
            sums: vec![Vec::new(); q.aggs.len()],
            extremes: q
                .aggs
                .iter()
                .map(|agg| Extremes::new(agg.input, agg.func == AggFunc::Min))
                .collect(),
            distinct: q.aggs.iter().map(|_| Distinct::default()).collect(),
            kernel: None,
            summed: Vec::new(),
            summed_columns: Vec::new(),
            counted_columns: Vec::new(),
            sparse: SparseGroups::default(),
        };
        if q.group_by.is_empty() {
            a.group_index(Vec::new());
        }
        // The kernel's shape: no key or one `I64` key; `COUNT` of anything, `SUM` and `AVG`
        // of `I64` inputs (`F64` sums keep today's row order; MIN/MAX use typed `Extremes`).
        let key_ok = match q.group_by.as_slice() {
            [] => true,
            [_] => q.output[0].1.physical() == PhysicalType::I64,
            _ => false,
        };
        let aggs_ok = q.aggs.iter().all(|agg| match (agg.func, agg.column) {
            (AggFunc::Count, _) => true,
            (AggFunc::Sum | AggFunc::Avg, Some(_)) => agg.input.physical() == PhysicalType::I64,
            _ => false,
        });
        if key_ok && aggs_ok {
            a.summed = (0..q.aggs.len())
                .filter(|i| matches!(q.aggs[*i].func, AggFunc::Sum | AggFunc::Avg))
                .collect();
            a.summed_columns = a
                .summed
                .iter()
                .map(|i| q.aggs[*i].column.expect("a summed column"))
                .collect();
            a.counted_columns = q.aggs.iter().filter_map(|agg| agg.column).collect();
            a.counted_columns.sort_unstable();
            a.counted_columns.dedup();
            a.kernel = Some(Kernel::new(!q.group_by.is_empty(), a.summed.len()));
        }
        a
    }

    /// The group with a key of hash `hash` that `is_key` accepts (by the group's slot in
    /// the key columns).
    fn find_group(&self, hash: u64, is_key: impl Fn(&[Column], usize) -> bool) -> Option<u32> {
        self.table.find(hash, |g| is_key(&self.keys, g))
    }

    fn group_index(&mut self, key: Vec<Value>) -> u32 {
        let hash = crate::kernels::key_hash(&key);
        let found = self.find_group(hash, |keys, g| {
            keys.iter()
                .zip(&key)
                .all(|(col, v)| crate::kernels::slot_is(col, g, v))
        });
        match found {
            Some(g) => g,
            None => {
                for (col, v) in self.keys.iter_mut().zip(&key) {
                    col.push(v);
                }
                self.new_group(hash)
            }
        }
    }

    /// The group of row `r` of the key `columns`, found by the row's stored values: no key
    /// of values is built.
    fn group_index_at(&mut self, columns: &[&Column], r: usize) -> u32 {
        let hash = crate::kernels::slots_hash(columns, r);
        let found = self.find_group(hash, |keys, g| {
            keys.iter()
                .zip(columns)
                .all(|(key, col)| crate::kernels::slots_same(col, r, key, g))
        });
        match found {
            Some(g) => g,
            None => {
                for (key, col) in self.keys.iter_mut().zip(columns) {
                    key.push_from(col, r);
                }
                self.new_group(hash)
            }
        }
    }

    /// The group of each of `rows` by one lookup a row, the rows' hashes computed a column
    /// at a time: for batches whose rows are mostly groups of their own.
    fn groups_by_hash(&mut self, columns: &[&Column], rows: &[usize]) -> Vec<u32> {
        // Per key column of dictionary codes without strings outside the dictionary: each
        // code's hash and one string, filled for the codes of this batch's rows.
        for (k, col) in columns.iter().enumerate() {
            let ColumnVec::Dict(d) = col.data() else {
                self.code_texts[k] = None;
                continue;
            };
            let kept = self.code_texts[k]
                .as_ref()
                .is_some_and(|t| std::sync::Arc::ptr_eq(&t.dict, &d.dict));
            if !kept {
                // A dictionary far larger than the batch is not worth its table.
                let fits = d.extra().is_empty() && d.dict.len() <= 16 * rows.len() + 64;
                self.code_texts[k] = fits.then(|| CodeTexts {
                    dict: d.dict.clone(),
                    hashes: vec![0; d.dict.len()],
                    strings: vec![None; d.dict.len()],
                });
            }
            let Some(texts) = &mut self.code_texts[k] else {
                continue;
            };
            let valid = col.validity();
            for &r in rows {
                let code = d.codes[r] as usize;
                if valid[r] && texts.strings[code].is_none() {
                    let s = &d.dict[code];
                    let one = match self.strings.get(&**s) {
                        Some(one) => one.clone(),
                        None => {
                            self.strings.insert(s.clone());
                            s.clone()
                        }
                    };
                    texts.hashes[code] = crate::kernels::text_hash(&one);
                    texts.strings[code] = Some(one);
                }
            }
        }
        let texts = std::mem::take(&mut self.code_texts);
        let of_code: Vec<Option<&[u64]>> = texts
            .iter()
            .map(|t| t.as_ref().map(|t| &t.hashes[..]))
            .collect();
        let hashes = crate::kernels::rows_hash(columns, rows, &of_code);
        // The row's text of a column of codes (`None`: NULL, or another column).
        let text_at = |k: usize, r: usize| -> Option<&std::sync::Arc<str>> {
            let t = texts[k].as_ref()?;
            let ColumnVec::Dict(d) = columns[k].data() else {
                return None;
            };
            t.strings[d.codes[r] as usize]
                .as_ref()
                .filter(|_| columns[k].validity()[r])
        };
        let mut group_of = Vec::with_capacity(rows.len());
        for (rows, hashes) in rows.chunks(64).zip(hashes.chunks(64)) {
            self.table.touch(hashes);
            for (&r, &hash) in rows.iter().zip(hashes) {
                let found = self.find_group(hash, |keys, g| {
                    keys.iter().zip(columns).enumerate().all(|(k, (key, col))| {
                        match (text_at(k, r), key.data()) {
                            (Some(s), ColumnVec::Text(v)) if key.validity()[g] => {
                                std::sync::Arc::ptr_eq(s, &v[g]) || **s == *v[g]
                            }
                            _ => crate::kernels::slots_same(col, r, key, g),
                        }
                    })
                });
                group_of.push(match found {
                    Some(g) => g,
                    None => {
                        for (k, (key, col)) in self.keys.iter_mut().zip(columns).enumerate() {
                            match text_at(k, r) {
                                Some(s) => key.push(&Value::Text(s.clone())),
                                None => key.push_from(col, r),
                            }
                        }
                        self.new_group(hash)
                    }
                });
            }
        }
        self.code_texts = texts;
        group_of
    }

    /// The group whose key the caller has just pushed onto the key columns.
    fn new_group(&mut self, hash: u64) -> u32 {
        let g = u32::try_from(self.counts.len()).expect("groups fit in u32");
        crate::kernels::count_group_keys(1);
        crate::budget::charge(crate::budget::GROUP_BYTES);
        let made = self.table.insert(hash);
        debug_assert_eq!(made, g);
        self.counts.push(0);
        // A slot only where the aggregate reads one: sums of a column, extremes of MIN/MAX.
        for ((s, e), agg) in self
            .sums
            .iter_mut()
            .zip(&mut self.extremes)
            .zip(&self.q.aggs)
        {
            if agg.column.is_some() {
                s.push(Sums::default());
            }
            if matches!(agg.func, AggFunc::Min | AggFunc::Max) {
                e.push_group();
            }
        }
        g
    }

    /// Folds the selected `rows` of `batch`: by the typed kernel when every row is selected
    /// and the key and aggregated columns hold no NULL (spec "Executor": one NULL rule),
    /// otherwise by today's per-row fold ([`Aggregator::fold_rows`]).
    fn fold(&mut self, layout: &Layout<'_>, batch: &Batch, rows: &[usize]) {
        if rows.len() == batch.len() {
            self.fold_all(layout, batch);
        } else {
            self.fold_rows(layout, batch, rows);
        }
    }

    /// Folds every row of `batch` (no residual filter): the kernel, then today's fold for the
    /// rows it left (a NULL, another type, a key beyond the typed array's span).
    pub(crate) fn fold_all(&mut self, layout: &Layout<'_>, batch: &Batch) {
        let n = batch.len();
        let mut flushed: Vec<Vec<SlotTotals>> = Vec::new();
        let mut done = 0;
        if let Some(kernel) = &mut self.kernel
            && n > 0
        {
            let q = self.q;
            let int = |c| match layout.column(batch, c).data() {
                ColumnVec::Int64(v) => Some(v.as_slice()),
                _ => None,
            };
            let no_nulls = |c| crate::kernels::all_valid(layout.column(batch, c).validity());
            let key = q.group_by.first().copied();
            // Each aggregated column once (`COUNT(v)` and `SUM(v)` read one column).
            let counted_ok = self.counted_columns.iter().copied().all(no_nulls);
            let keys = key.map(int);
            let inputs: Option<Vec<&[i64]>> = self.summed_columns.iter().map(|c| int(*c)).collect();
            match (keys, inputs) {
                (Some(None), _) | (_, None) => {}
                (keys, Some(inputs)) if counted_ok && key.is_none_or(no_nulls) => {
                    let keys = keys.flatten();
                    let mut from = 0;
                    done = loop {
                        match kernel.fold(keys, &inputs, n, from) {
                            Step::Done => break n,
                            Step::Rest { from } => break from,
                            Step::Rebase { from: at, lo, hi } => {
                                // The window's integer totals go to the groups (as at
                                // `finish`), and new slots cover the rest of the batch.
                                let totals = kernel.take_totals();
                                kernel.rebase(lo, hi);
                                flushed.push(totals);
                                from = at;
                            }
                        }
                    };
                    crate::kernels::count_kernel_rows(done);
                    // Phase 68: the rows beyond the kernel's span, still typed.
                    if let Some(keys) = keys
                        && done < n
                    {
                        self.sparse.fold(keys, &inputs, done);
                        done = n;
                    }
                }
                _ => {}
            }
        }
        for totals in flushed {
            self.merge_totals(totals);
        }
        if done < n {
            if done == 0 && self.q.group_by.is_empty() {
                self.fold_whole_ungrouped(layout, batch);
            } else if done == 0 {
                self.fold_whole_grouped(layout, batch);
            } else {
                let rest: Vec<usize> = (done..n).collect();
                self.fold_rows(layout, batch, &rest);
            }
        }
    }

    /// Whole-batch ungrouped fold (`0..batch.len()`, group `0`), avoiding `(0..n)` and `group_of`
    /// allocations on every batch.
    fn fold_whole_ungrouped(&mut self, layout: &Layout<'_>, batch: &Batch) {
        let q = self.q;
        let n = batch.len();
        self.counts[0] += n;
        for (a, agg) in q.aggs.iter().enumerate() {
            let Some(c) = agg.column else {
                continue;
            };
            let src = layout.column(batch, c);
            match agg.func {
                AggFunc::Min | AggFunc::Max => {
                    let is_min = agg.func == AggFunc::Min;
                    if !self.extremes[a].accumulate_all(src, is_min) {
                        let zeros = vec![0; n];
                        self.extremes[a].accumulate_whole(src, &zeros, is_min);
                    }
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg => {
                    crate::kernels::accumulate_all(src, &mut self.sums[a][0]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct => {
                    let (rows, group_of) = self.distinct[a].first_rows_whole(src);
                    accumulate(src, &rows, &group_of, &mut self.sums[a]);
                }
            }
        }
    }

    /// Whole-batch grouped fold (`0..batch.len()`), avoiding `(0..n)` and per-batch `group_of`
    /// allocations whenever a dense key lookup applies, and using whole-batch typed loops for
    /// `Extremes` and `Sums`.
    fn fold_whole_grouped(&mut self, layout: &Layout<'_>, batch: &Batch) {
        let q = self.q;
        let n = batch.len();
        let columns: Vec<&Column> = q
            .group_by
            .iter()
            .map(|c| layout.column(batch, *c))
            .collect();
        let mut group_of = std::mem::take(&mut self.group_buf);
        let dense = self.dense_group_of_whole(&columns, &mut group_of);
        if !dense {
            self.group_buf = group_of;
            let rest: Vec<usize> = (0..n).collect();
            self.fold_rows(layout, batch, &rest);
            return;
        }
        debug_assert_eq!(group_of.len(), n);
        for &g in &group_of {
            self.counts[g as usize] += 1;
        }
        let mut rows_scratch: Option<Vec<usize>> = None;
        for (a, agg) in q.aggs.iter().enumerate() {
            let Some(c) = agg.column else {
                continue;
            };
            let src = layout.column(batch, c);
            match agg.func {
                AggFunc::Min | AggFunc::Max => {
                    let is_min = agg.func == AggFunc::Min;
                    self.extremes[a].accumulate_whole(src, &group_of, is_min);
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg => {
                    crate::kernels::accumulate_whole(src, &group_of, &mut self.sums[a]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct => {
                    let rows = rows_scratch.get_or_insert_with(|| (0..n).collect());
                    let (r, g) = self.distinct[a].first_rows(src, rows, &group_of);
                    accumulate(src, &r, &g, &mut self.sums[a]);
                }
            }
        }
        self.group_buf = group_of;
    }

    /// Computes `(lo, span)` of `xs` when `hi - lo + 1 <= max_span`, stopping early otherwise.
    fn int_span_within(xs: &[i64], max_span: usize) -> Option<(i64, usize)> {
        if xs.is_empty() || max_span == 0 {
            return None;
        }
        let mut lo = i64::MAX;
        let mut hi = i64::MIN;
        for &x in xs {
            lo = lo.min(x);
            hi = hi.max(x);
            if i128::from(hi) - i128::from(lo) >= max_span as i128 {
                return None;
            }
        }
        let span = usize::try_from(i128::from(hi) - i128::from(lo) + 1).ok()?;
        Some((lo, span))
    }

    /// Resolves every row `0..batch.len()` of `columns` into `out` via a direct-indexed cache
    /// (1-key `Dict`, 1-key `I64`, 2-key `(I64, Dict)`/`(Dict, I64)`, or 2-key `(I64, I64)`).
    /// Returns `false` if the keys do not qualify (wide span, NULL integer key, extras, >2 keys).
    fn dense_group_of_whole(&mut self, columns: &[&Column], out: &mut Vec<u32>) -> bool {
        match columns {
            [col] => match col.data() {
                ColumnVec::Dict(_) => self.dict_group_of_whole(col, out),
                ColumnVec::Int64(xs) => self.int_group_of_whole(col, xs, out),
                _ => false,
            },
            [c0, c1] => match (c0.data(), c1.data()) {
                (ColumnVec::Int64(xs), ColumnVec::Dict(d)) => {
                    self.int_dict_pair_group_of_whole(c0, xs, c1, d, false, out)
                }
                (ColumnVec::Dict(d), ColumnVec::Int64(xs)) => {
                    self.int_dict_pair_group_of_whole(c1, xs, c0, d, true, out)
                }
                (ColumnVec::Int64(x0), ColumnVec::Int64(x1)) => {
                    self.int_int_pair_group_of_whole(c0, x0, c1, x1, out)
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Whole-batch 1-key `Dict` direct group lookup into `out`.
    fn dict_group_of_whole(&mut self, col: &Column, out: &mut Vec<u32>) -> bool {
        let ColumnVec::Dict(d) = col.data() else {
            return false;
        };
        if !d.extra().is_empty() {
            return false;
        }
        let mut groups = match self.dict_groups.take() {
            Some((dict, groups)) if std::sync::Arc::ptr_eq(&dict, &d.dict) => groups,
            Some((dict, groups)) => {
                let mut carried = vec![u32::MAX; d.dict.len()];
                let mut old = 0;
                for (code, s) in d.dict.iter().enumerate() {
                    while old < dict.len() && dict[old].as_ref() < s.as_ref() {
                        old += 1;
                    }
                    if old < dict.len() && dict[old] == *s {
                        carried[code] = groups[old];
                    }
                }
                carried
            }
            None => vec![u32::MAX; d.dict.len()],
        };
        out.clear();
        out.reserve(d.codes.len());
        if crate::kernels::all_valid(col.validity()) {
            for &code in &d.codes {
                let code = code as usize;
                if groups[code] == u32::MAX {
                    groups[code] = self.group_index(vec![Value::Text(d.dict[code].clone())]);
                }
                out.push(groups[code]);
            }
        } else {
            let mut null = None;
            for (&code, &ok) in d.codes.iter().zip(col.validity()) {
                let g = if ok {
                    let code = code as usize;
                    if groups[code] == u32::MAX {
                        groups[code] = self.group_index(vec![Value::Text(d.dict[code].clone())]);
                    }
                    groups[code]
                } else {
                    match null {
                        Some(g) => g,
                        None => *null.insert(self.group_index(vec![Value::Null])),
                    }
                };
                out.push(g);
            }
        }
        self.dict_groups = Some((d.dict.clone(), groups));
        true
    }

    /// Whole-batch 1-key `I64` direct group lookup into `out` (all non-NULL, span <= `DENSE_GROUP_MAX`).
    fn int_group_of_whole(&mut self, col: &Column, xs: &[i64], out: &mut Vec<u32>) -> bool {
        if !crate::kernels::all_valid(col.validity()) {
            return false;
        }
        let mut cache = match self.int_groups.take() {
            Some(c) => c,
            None => {
                let Some((lo, span)) = Self::int_span_within(xs, DENSE_GROUP_MAX) else {
                    return false;
                };
                DenseIntGroups {
                    base: lo,
                    groups: vec![u32::MAX; span],
                }
            }
        };
        let key_type = self.q.output[0].1;
        out.clear();
        out.reserve(xs.len());
        let mut i = 0;
        while i < xs.len() {
            let x = xs[i];
            let off = (x as u64).wrapping_sub(cache.base as u64);
            if off >= cache.groups.len() as u64 {
                let Some((b_lo, b_span)) = Self::int_span_within(&xs[i..], DENSE_GROUP_MAX) else {
                    self.int_groups = Some(cache);
                    return false;
                };
                let b_hi = i128::from(b_lo) + b_span as i128 - 1;
                let old_lo = i128::from(cache.base);
                let old_hi = old_lo + cache.groups.len() as i128 - 1;
                let new_lo = old_lo.min(i128::from(b_lo));
                let new_hi = old_hi.max(b_hi);
                let new_span = new_hi - new_lo + 1;
                if new_span > DENSE_GROUP_MAX as i128 {
                    self.int_groups = Some(cache);
                    return false;
                }
                let new_span = usize::try_from(new_span).expect("fits");
                let shift = usize::try_from(old_lo - new_lo).expect("fits");
                let mut grown = vec![u32::MAX; new_span];
                grown[shift..shift + cache.groups.len()].copy_from_slice(&cache.groups);
                cache.base = i64::try_from(new_lo).expect("fits");
                cache.groups = grown;
                continue;
            }
            let slot = off as usize;
            let mut g = cache.groups[slot];
            if g == u32::MAX {
                let key = Value::from_physical(key_type, rizzdb_core::Physical::I64(x));
                g = self.group_index(vec![key]);
                cache.groups[slot] = g;
            }
            out.push(g);
            i += 1;
        }
        self.int_groups = Some(cache);
        true
    }

    /// Whole-batch 2-key `(I64, Dict)` (`dict_first == false`) or `(Dict, I64)` (`dict_first == true`)
    /// direct 2D group lookup into `out` (`int_span * dict.len() <= DENSE_GROUP_MAX`).
    fn int_dict_pair_group_of_whole(
        &mut self,
        int_col: &Column,
        xs: &[i64],
        dict_col: &Column,
        d: &rizzdb_core::Dict,
        dict_first: bool,
        out: &mut Vec<u32>,
    ) -> bool {
        let dict_len = d.dict.len();
        if dict_len == 0
            || !d.extra().is_empty()
            || dict_len > DENSE_GROUP_MAX
            || !crate::kernels::all_valid(int_col.validity())
            || !crate::kernels::all_valid(dict_col.validity())
        {
            return false;
        }
        let max_int_span = DENSE_GROUP_MAX / dict_len;
        let mut cache = match self.pair_groups.take() {
            Some(c) if std::sync::Arc::ptr_eq(&c.dict, &d.dict) => c,
            Some(c) => {
                if c.int_span > max_int_span {
                    return false;
                }
                let mut carried = vec![u32::MAX; c.int_span * dict_len];
                let old_dict_len = c.dict.len();
                let mut old_c = 0;
                for (new_c, s) in d.dict.iter().enumerate() {
                    while old_c < old_dict_len && c.dict[old_c].as_ref() < s.as_ref() {
                        old_c += 1;
                    }
                    if old_c < old_dict_len && c.dict[old_c] == *s {
                        for row in 0..c.int_span {
                            carried[row * dict_len + new_c] = c.groups[row * old_dict_len + old_c];
                        }
                    }
                }
                DensePairGroups {
                    base: c.base,
                    int_span: c.int_span,
                    dict: d.dict.clone(),
                    groups: carried,
                }
            }
            None => {
                let Some((lo, span)) = Self::int_span_within(xs, max_int_span) else {
                    return false;
                };
                DensePairGroups {
                    base: lo,
                    int_span: span,
                    dict: d.dict.clone(),
                    groups: vec![u32::MAX; span * dict_len],
                }
            }
        };
        let int_type = self.q.output[usize::from(dict_first)].1;
        out.clear();
        out.reserve(xs.len());
        let mut i = 0;
        while i < xs.len() {
            let x = xs[i];
            let off = (x as u64).wrapping_sub(cache.base as u64);
            if off >= cache.int_span as u64 {
                let Some((b_lo, b_span)) = Self::int_span_within(&xs[i..], max_int_span) else {
                    self.pair_groups = Some(cache);
                    return false;
                };
                let b_hi = i128::from(b_lo) + b_span as i128 - 1;
                let old_lo = i128::from(cache.base);
                let old_hi = old_lo + cache.int_span as i128 - 1;
                let new_lo = old_lo.min(i128::from(b_lo));
                let new_hi = old_hi.max(b_hi);
                let new_span = new_hi - new_lo + 1;
                if new_span > max_int_span as i128 {
                    self.pair_groups = Some(cache);
                    return false;
                }
                let new_span = usize::try_from(new_span).expect("fits");
                let shift = usize::try_from(old_lo - new_lo).expect("fits");
                let mut grown = vec![u32::MAX; new_span * dict_len];
                grown[shift * dict_len..(shift + cache.int_span) * dict_len]
                    .copy_from_slice(&cache.groups);
                cache.base = i64::try_from(new_lo).expect("fits");
                cache.int_span = new_span;
                cache.groups = grown;
                continue;
            }
            let code = d.codes[i] as usize;
            let slot = off as usize * dict_len + code;
            let mut g = cache.groups[slot];
            if g == u32::MAX {
                let iv = Value::from_physical(int_type, rizzdb_core::Physical::I64(x));
                let tv = Value::Text(d.dict[code].clone());
                let key = if dict_first {
                    vec![tv, iv]
                } else {
                    vec![iv, tv]
                };
                g = self.group_index(key);
                cache.groups[slot] = g;
            }
            out.push(g);
            i += 1;
        }
        self.pair_groups = Some(cache);
        true
    }

    /// Whole-batch 2-key `(I64, I64)` direct 2D group lookup into `out`
    /// (`span0 * span1 <= DENSE_GROUP_MAX`).
    fn int_int_pair_group_of_whole(
        &mut self,
        c0: &Column,
        x0: &[i64],
        c1: &Column,
        x1: &[i64],
        out: &mut Vec<u32>,
    ) -> bool {
        if !crate::kernels::all_valid(c0.validity()) || !crate::kernels::all_valid(c1.validity()) {
            return false;
        }
        let mut cache = match self.int_pair_groups.take() {
            Some(c) => c,
            None => {
                let Some((lo0, span0)) = Self::int_span_within(x0, DENSE_GROUP_MAX) else {
                    return false;
                };
                let max1 = DENSE_GROUP_MAX / span0;
                let Some((lo1, span1)) = Self::int_span_within(x1, max1) else {
                    return false;
                };
                DenseIntPairGroups {
                    base0: lo0,
                    span0,
                    base1: lo1,
                    span1,
                    groups: vec![u32::MAX; span0 * span1],
                }
            }
        };
        let t0 = self.q.output[0].1;
        let t1 = self.q.output[1].1;
        out.clear();
        out.reserve(x0.len());
        let mut i = 0;
        while i < x0.len() {
            let v0 = x0[i];
            let v1 = x1[i];
            let off0 = (v0 as u64).wrapping_sub(cache.base0 as u64);
            let off1 = (v1 as u64).wrapping_sub(cache.base1 as u64);
            if off0 >= cache.span0 as u64 || off1 >= cache.span1 as u64 {
                let Some((b0, s0)) = Self::int_span_within(&x0[i..], DENSE_GROUP_MAX) else {
                    self.int_pair_groups = Some(cache);
                    return false;
                };
                let new_lo0 = i128::from(cache.base0).min(i128::from(b0));
                let new_hi0 = (i128::from(cache.base0) + cache.span0 as i128 - 1)
                    .max(i128::from(b0) + s0 as i128 - 1);
                let new_span0 = new_hi0 - new_lo0 + 1;
                if new_span0 > DENSE_GROUP_MAX as i128 {
                    self.int_pair_groups = Some(cache);
                    return false;
                }
                let new_span0 = usize::try_from(new_span0).expect("fits");
                let max1 = DENSE_GROUP_MAX / new_span0;
                let Some((b1, s1)) = Self::int_span_within(&x1[i..], max1) else {
                    self.int_pair_groups = Some(cache);
                    return false;
                };
                let new_lo1 = i128::from(cache.base1).min(i128::from(b1));
                let new_hi1 = (i128::from(cache.base1) + cache.span1 as i128 - 1)
                    .max(i128::from(b1) + s1 as i128 - 1);
                let new_span1 = new_hi1 - new_lo1 + 1;
                if new_span1 > max1 as i128 {
                    self.int_pair_groups = Some(cache);
                    return false;
                }
                let new_span1 = usize::try_from(new_span1).expect("fits");
                let shift0 = usize::try_from(i128::from(cache.base0) - new_lo0).expect("fits");
                let shift1 = usize::try_from(i128::from(cache.base1) - new_lo1).expect("fits");
                let mut grown = vec![u32::MAX; new_span0 * new_span1];
                for r0 in 0..cache.span0 {
                    let dst = (r0 + shift0) * new_span1 + shift1;
                    let src = r0 * cache.span1;
                    grown[dst..dst + cache.span1]
                        .copy_from_slice(&cache.groups[src..src + cache.span1]);
                }
                cache.base0 = i64::try_from(new_lo0).expect("fits");
                cache.span0 = new_span0;
                cache.base1 = i64::try_from(new_lo1).expect("fits");
                cache.span1 = new_span1;
                cache.groups = grown;
                continue;
            }
            let slot = off0 as usize * cache.span1 + off1 as usize;
            let mut g = cache.groups[slot];
            if g == u32::MAX {
                g = self.group_index(vec![
                    Value::from_physical(t0, rizzdb_core::Physical::I64(v0)),
                    Value::from_physical(t1, rizzdb_core::Physical::I64(v1)),
                ]);
                cache.groups[slot] = g;
            }
            out.push(g);
            i += 1;
        }
        self.int_pair_groups = Some(cache);
        true
    }

    /// Today's per-row fold of the selected `rows` of `batch` (the kernel's oracle).
    fn fold_rows(&mut self, layout: &Layout<'_>, batch: &Batch, rows: &[usize]) {
        let q = self.q;
        // Every row of the batch into the one group of a query without GROUP BY: the columns
        // folded in place.
        let whole = q.group_by.is_empty() && !rows.is_empty() && rows.len() == batch.len();
        let group_of: Vec<u32> = if whole {
            self.counts[0] += rows.len();
            Vec::new()
        } else if q.group_by.is_empty() {
            vec![0; rows.len()]
        } else {
            let columns: Vec<&Column> = q
                .group_by
                .iter()
                .map(|c| layout.column(batch, *c))
                .collect();
            match self.dict_group_of(&columns, rows) {
                Some(group_of) => group_of,
                None if self.direct => {
                    let group_of = self.groups_by_hash(&columns, rows);
                    // Few groups in all: the next batch is grouped on its own again.
                    self.direct = self.counts.len() * 4 > rows.len();
                    group_of
                }
                None => {
                    let (firsts, local) = crate::kernels::group_firsts(&columns, rows);
                    self.direct = rows.len() >= 64 && firsts.len() * 4 > rows.len();
                    let global: Vec<u32> = firsts
                        .iter()
                        .map(|r| self.group_index_at(&columns, *r))
                        .collect();
                    local.iter().map(|l| global[*l as usize]).collect()
                }
            }
        };
        for g in &group_of {
            self.counts[*g as usize] += 1;
        }
        for (a, agg) in q.aggs.iter().enumerate() {
            let Some(c) = agg.column else {
                continue; // COUNT(*): the counts
            };
            let src = layout.column(batch, c);
            match agg.func {
                AggFunc::Min | AggFunc::Max => {
                    let is_min = agg.func == AggFunc::Min;
                    if !(whole && self.extremes[a].accumulate_all(src, is_min)) {
                        // Any other column (a text) row by row, each into group 0.
                        let zeros;
                        let groups = if group_of.len() == rows.len() {
                            &group_of
                        } else {
                            zeros = vec![0; rows.len()];
                            &zeros
                        };
                        self.extremes[a].accumulate(src, rows, groups, is_min);
                    }
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg if whole => {
                    crate::kernels::accumulate_all(src, &mut self.sums[a][0]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct if whole => {
                    let (rows, group_of) = self.distinct[a].first_rows_whole(src);
                    accumulate(src, &rows, &group_of, &mut self.sums[a]);
                }
                AggFunc::CountDistinct | AggFunc::SumDistinct | AggFunc::AvgDistinct => {
                    let (rows, group_of) = self.distinct[a].first_rows(src, rows, &group_of);
                    accumulate(src, &rows, &group_of, &mut self.sums[a]);
                }
                AggFunc::Count | AggFunc::Sum | AggFunc::Avg => {
                    accumulate(src, rows, &group_of, &mut self.sums[a]);
                }
            }
        }
    }

    /// The groups of `rows` for one key column of dictionary codes without strings outside
    /// its dictionary: each code's group from the table kept across the batches of one
    /// dictionary ([`Aggregator::dict_groups`]), found through the key index at its first
    /// row. `None` for any other key.
    fn dict_group_of(&mut self, columns: &[&Column], rows: &[usize]) -> Option<Vec<u32>> {
        let [col] = columns else {
            return None;
        };
        let ColumnVec::Dict(d) = col.data() else {
            return None;
        };
        if !d.extra().is_empty() {
            return None;
        }
        let mut groups = match self.dict_groups.take() {
            Some((dict, groups)) if std::sync::Arc::ptr_eq(&dict, &d.dict) => groups,
            // Another dictionary (the next row group's): the groups of the strings both hold
            // carry over by a merge of the two sorted lists.
            Some((dict, groups)) => {
                let mut carried = vec![u32::MAX; d.dict.len()];
                let mut old = 0;
                for (code, s) in d.dict.iter().enumerate() {
                    while old < dict.len() && dict[old].as_ref() < s.as_ref() {
                        old += 1;
                    }
                    if old < dict.len() && dict[old] == *s {
                        carried[code] = groups[old];
                    }
                }
                carried
            }
            None => vec![u32::MAX; d.dict.len()],
        };
        let mut null = None;
        let mut group_of = Vec::with_capacity(rows.len());
        // Every row (the rows ascend) of a column without a NULL: the codes in place.
        if rows.len() == d.codes.len() && crate::kernels::all_valid(col.validity()) {
            for code in &d.codes {
                let code = *code as usize;
                if groups[code] == u32::MAX {
                    groups[code] = self.group_index(vec![Value::Text(d.dict[code].clone())]);
                }
                group_of.push(groups[code]);
            }
            self.dict_groups = Some((d.dict.clone(), groups));
            return Some(group_of);
        }
        for &r in rows {
            let g = if col.validity()[r] {
                let code = d.codes[r] as usize;
                if groups[code] == u32::MAX {
                    groups[code] = self.group_index(vec![Value::Text(d.dict[code].clone())]);
                }
                groups[code]
            } else {
                match null {
                    Some(g) => g,
                    None => *null.insert(self.group_index(vec![Value::Null])),
                }
            };
            group_of.push(g);
        }
        self.dict_groups = Some((d.dict.clone(), groups));
        Some(group_of)
    }

    /// Adds the kernel's slots to their groups (each typed key becomes a `Value` once, here).
    fn merge_kernel(&mut self) {
        let kernel = match self.kernel.take() {
            Some(kernel) => kernel.totals(),
            None => Vec::new(),
        };
        let sparse = std::mem::take(&mut self.sparse);
        if self.q.group_by.is_empty() || !self.counts.is_empty() {
            self.merge_totals(kernel);
            self.merge_totals(sparse.totals());
            return;
        }
        let sparse_len = match &sparse {
            SparseGroups::Empty => 0,
            SparseGroups::Zero { len, .. } | SparseGroups::One { len, .. } => *len,
            SparseGroups::Many { keys, .. } => keys.len(),
        };
        let n = kernel.len() + sparse_len;
        crate::budget::charge(n.saturating_mul(crate::budget::GROUP_BYTES));
        if n > 0 {
            self.keys[0] = Column::with_capacity(self.q.output[0].1, n);
            self.counts.reserve(n);
            for (s, agg) in self.sums.iter_mut().zip(&self.q.aggs) {
                if agg.column.is_some() {
                    s.reserve(n);
                }
            }
        }
        let mut kernel = kernel.into_iter().peekable();
        match sparse {
            SparseGroups::Empty => {}
            SparseGroups::Zero { mut slots, .. } => {
                slots.retain(|s| s.rows > 0);
                slots.sort_unstable_by_key(|s| s.key);
                for s in slots {
                    while let Some(t) = kernel.next_if(|t| t.key < s.key) {
                        self.push_group(t.key, t.rows, |a| t.sums[a]);
                    }
                    let extra_rows = kernel.next_if(|t| t.key == s.key).map_or(0, |t| t.rows);
                    self.push_group(s.key, s.rows + extra_rows, |_| 0);
                }
            }
            SparseGroups::One { mut slots, .. } => {
                slots.retain(|s| s.rows > 0);
                slots.sort_unstable_by_key(|s| s.key);
                for s in slots {
                    while let Some(t) = kernel.next_if(|t| t.key < s.key) {
                        self.push_group(t.key, t.rows, |a| t.sums[a]);
                    }
                    let both = kernel.next_if(|t| t.key == s.key);
                    let (extra_rows, extra_sum) = match &both {
                        Some(t) => (t.rows, t.sums[0]),
                        None => (0, 0),
                    };
                    self.push_group(s.key, s.rows + extra_rows, |_| s.sum + extra_sum);
                }
            }
            SparseGroups::Many {
                keys, rows, sums, ..
            } => {
                let mut order: Vec<u32> = (0..u32::try_from(keys.len()).expect("fits")).collect();
                order.sort_unstable_by_key(|s| keys[*s as usize]);
                for slot in order {
                    let slot = slot as usize;
                    let key = keys[slot];
                    while let Some(t) = kernel.next_if(|t| t.key < key) {
                        self.push_group(t.key, t.rows, |a| t.sums[a]);
                    }
                    let both = kernel.next_if(|t| t.key == key);
                    let (krows, more) = match &both {
                        Some(t) => (t.rows, Some(&t.sums)),
                        None => (0, None),
                    };
                    self.push_group(key, rows[slot] + krows, |a| {
                        sums[a][slot] + more.map_or(0, |m| m[a])
                    });
                }
            }
        }
        for t in kernel {
            self.push_group(t.key, t.rows, |a| t.sums[a]);
        }
    }

    /// A new group of key `key` with `rows` rows and the summed aggregates' sums `sum_at`
    /// (by kernel order), without the key index: only for the last groups made
    /// ([`Aggregator::merge_kernel`]), distinct keys.
    fn push_group(&mut self, key: i64, rows: u64, sum_at: impl Fn(usize) -> i128) {
        let q = self.q;
        crate::kernels::count_group_keys(1);
        self.keys[0].push_i64(key);
        self.counts
            .push(usize::try_from(rows).expect("rows fit usize"));
        let rows = i64::try_from(rows).expect("rows fit i64");
        let mut summed = 0;
        for (a, agg) in q.aggs.iter().enumerate() {
            if agg.column.is_some() {
                let mut s = Sums {
                    non_null: rows,
                    ..Sums::default()
                };
                if matches!(agg.func, AggFunc::Sum | AggFunc::Avg) {
                    s.int = sum_at(summed);
                    summed += 1;
                }
                self.sums[a].push(s);
            }
        }
    }

    /// Adds kernel slot totals to their groups (at `finish`, and at a re-base's flush).
    fn merge_totals(&mut self, totals: Vec<SlotTotals>) {
        let q = self.q;
        for t in totals {
            let g = if q.group_by.is_empty() {
                0
            } else {
                let key = Value::from_physical(q.output[0].1, rizzdb_core::Physical::I64(t.key));
                self.group_index(vec![key])
            } as usize;
            let rows = i64::try_from(t.rows).expect("rows fit i64");
            self.counts[g] += usize::try_from(t.rows).expect("rows fit usize");
            let mut summed = t.sums.iter();
            for (a, agg) in q.aggs.iter().enumerate() {
                if agg.column.is_none() {
                    continue;
                }
                let s = &mut self.sums[a][g];
                s.non_null += rows;
                if matches!(agg.func, AggFunc::Sum | AggFunc::Avg) {
                    s.int += *summed.next().expect("a summed aggregate");
                }
            }
        }
    }

    /// Builds output columns directly from [`SparseGroups::Zero`] or [`SparseGroups::One`]
    /// (folding any remaining kernel slots into it) without allocating intermediate `counts` /
    /// `sums` tables or sorting keys ahead of `top_rows_by` / `order_rows`.
    fn finish_sparse_columns(&mut self) -> Result<(Vec<Column>, usize)> {
        let q = self.q;
        let kernel = match self.kernel.take() {
            Some(kernel) => kernel.totals(),
            None => Vec::new(),
        };
        let sparse = std::mem::take(&mut self.sparse);
        match sparse {
            SparseGroups::Zero { mut slots, mut len } => {
                for t in kernel {
                    SparseGroups::merge_zero(&mut slots, &mut len, t.key, t.rows);
                }
                slots.retain(|s| s.rows > 0);
                let n = slots.len();
                debug_assert_eq!(n, len);
                crate::kernels::count_group_keys(n);
                crate::budget::charge(n.saturating_mul(crate::budget::GROUP_BYTES));
                let mut columns = Vec::with_capacity(q.output.len());
                let mut key_col = Column::with_capacity(q.output[0].1, n);
                for s in &slots {
                    key_col.push_i64(s.key);
                }
                columns.push(key_col);
                for (a, agg) in q.aggs.iter().enumerate() {
                    debug_assert_eq!(agg.func, AggFunc::Count);
                    let col = int_column(
                        slots
                            .iter()
                            .map(|s| i64::try_from(s.rows).expect("fits"))
                            .collect(),
                        vec![true; n],
                    );
                    debug_assert_eq!(col.data_type(), q.output[1 + a].1);
                    columns.push(col);
                }
                Ok((columns, n))
            }
            SparseGroups::One { mut slots, mut len } => {
                for t in kernel {
                    SparseGroups::merge_one(&mut slots, &mut len, t.key, t.rows, t.sums[0]);
                }
                slots.retain(|s| s.rows > 0);
                let n = slots.len();
                debug_assert_eq!(n, len);
                crate::kernels::count_group_keys(n);
                crate::budget::charge(n.saturating_mul(crate::budget::GROUP_BYTES));
                let mut columns = Vec::with_capacity(q.output.len());
                let mut key_col = Column::with_capacity(q.output[0].1, n);
                for s in &slots {
                    key_col.push_i64(s.key);
                }
                columns.push(key_col);
                for (a, agg) in q.aggs.iter().enumerate() {
                    let out_type = q.output[1 + a].1;
                    let col = match agg.func {
                        AggFunc::Count => int_column(
                            slots
                                .iter()
                                .map(|s| i64::try_from(s.rows).expect("fits"))
                                .collect(),
                            vec![true; n],
                        ),
                        AggFunc::Sum if agg.input == DataType::Int64 => {
                            let mut vals = Vec::with_capacity(n);
                            for s in &slots {
                                vals.push(
                                    i64::try_from(s.sum)
                                        .map_err(|_| rizzdb_core::Error::NumericOverflow)?,
                                );
                            }
                            int_column(vals, vec![true; n])
                        }
                        AggFunc::Sum => {
                            let mut col = Column::with_capacity(out_type, n);
                            for s in &slots {
                                col.push(&agg.input.sum_finish(s.sum)?);
                            }
                            col
                        }
                        AggFunc::Avg => float_column(
                            slots.iter().map(|s| agg.input.avg_finish(s.sum, s.rows)),
                            vec![true; n],
                        ),
                        _ => unreachable!("only COUNT/SUM/AVG run on the sparse path"),
                    };
                    debug_assert_eq!(col.data_type(), out_type);
                    columns.push(col);
                }
                Ok((columns, n))
            }
            _ => unreachable!("finish_sparse_columns called only for Zero/One"),
        }
    }

    /// The output: groups in key order, then `ORDER BY` and `LIMIT`; one slot per group.
    pub(crate) fn finish(mut self) -> Result<(Option<ResultBatch>, Moves)> {
        let q = self.q;
        let (columns, n) = if self.counts.is_empty()
            && !q.group_by.is_empty()
            && matches!(
                self.sparse,
                SparseGroups::Zero { .. } | SparseGroups::One { .. }
            ) {
            self.finish_sparse_columns()?
        } else {
            self.merge_kernel();
            let n = self.counts.len();
            // Output columns in output order: group keys (per group, not per row), then aggregates.
            let mut columns: Vec<Column> = Vec::with_capacity(q.output.len());
            columns.append(&mut self.keys);
            for (a, (agg, ext)) in q.aggs.iter().zip(self.extremes).enumerate() {
                let out_type = q.output[q.group_by.len() + a].1;
                let col = match (agg.func, agg.column) {
                    (AggFunc::Count, None) => int_column(
                        self.counts
                            .iter()
                            .map(|c| i64::try_from(*c).expect("fits"))
                            .collect(),
                        vec![true; n],
                    ),
                    (AggFunc::Min | AggFunc::Max, Some(_)) => ext.into_column(out_type),
                    (func, Some(_)) => {
                        // A distinct aggregate's sums hold each value's first row only.
                        let func = func.plain().0;
                        let sums = &self.sums[a];
                        // NULL when no input was non-NULL (SUM/AVG); COUNT is never NULL.
                        let some: Vec<bool> = sums.iter().map(|s| s.non_null > 0).collect();
                        match func {
                            AggFunc::Count => {
                                int_column(sums.iter().map(|s| s.non_null).collect(), vec![true; n])
                            }
                            // ADR-0026 decision 5: an `I64` input (`Int64`, `Decimal`) sums its
                            // integers exactly in `i128`; the type finishes the result.
                            AggFunc::Sum if agg.input == DataType::Int64 => {
                                let mut col = Column::with_capacity(out_type, n);
                                for s in sums {
                                    if s.non_null == 0 {
                                        col.push_null();
                                    } else {
                                        let x = i64::try_from(s.int)
                                            .map_err(|_| rizzdb_core::Error::NumericOverflow)?;
                                        col.push_i64(x);
                                    }
                                }
                                col
                            }
                            AggFunc::Sum if agg.input.physical() == PhysicalType::I64 => {
                                let mut col = Column::with_capacity(out_type, n);
                                for s in sums {
                                    col.push(&if s.non_null == 0 {
                                        Value::Null
                                    } else {
                                        agg.input.sum_finish(s.int)?
                                    });
                                }
                                col
                            }
                            AggFunc::Sum => float_column(sums.iter().map(|s| s.float), some),
                            // ADR-0010: one rounding of the exact sum (and, for a decimal, the
                            // scale's power of ten).
                            AggFunc::Avg if agg.input.physical() == PhysicalType::I64 => {
                                float_column(
                                    sums.iter().map(|s| {
                                        agg.input
                                            .avg_finish(s.int, s.non_null.max(1).unsigned_abs())
                                    }),
                                    some,
                                )
                            }
                            #[allow(clippy::cast_precision_loss)]
                            AggFunc::Avg => float_column(
                                sums.iter().map(|s| s.float / s.non_null.max(1) as f64),
                                some,
                            ),
                            _ => {
                                unreachable!("MIN and MAX are handled above, DISTINCT is taken off")
                            }
                        }
                    }
                    (_, None) => unreachable!("only COUNT(*) has no column"),
                };
                debug_assert_eq!(col.data_type(), out_type);
                columns.push(col);
            }
            (columns, n)
        };
        // Groups in key order (the order of the keys' values, column by column), then
        // stably by ORDER BY on the outputs. Keys are distinct, so no two compare equal.
        let key_columns = &columns[..q.group_by.len()];
        let by_key = |a: &usize, b: &usize| {
            key_columns
                .iter()
                .map(|col| cmp_slots(col, *a, *b))
                .find(|o| *o != Ordering::Equal)
                .unwrap_or(Ordering::Equal)
        };
        let mut perm: Vec<usize> = (0..n).collect();
        let mut perm = {
            let outputs: Vec<&Column> = columns.iter().collect();
            match q.limit {
                // Phase 68: the first `limit` groups of the order (ties in key order), not a
                // sort of every group.
                Some(limit) if limit < n && !q.order_by.is_empty() => {
                    top_rows_by(&outputs, &q.order_by, perm, limit, by_key)
                }
                _ => {
                    perm.sort_unstable_by(by_key);
                    order_rows(&outputs, &q.order_by, perm)
                }
            }
        };
        if let Some(limit) = q.limit {
            perm.truncate(limit);
        }
        let positions: Vec<usize> = (0..columns.len()).collect();
        Ok(emit(columns, n, &positions, &perm))
    }
}

/// Aggregates the selected rows of one batch ([`Aggregator`]).
fn aggregate(
    q: &BoundQuery,
    layout: &Layout<'_>,
    batch: &Batch,
    rows: &[usize],
) -> Result<(Option<ResultBatch>, Moves)> {
    let mut a = Aggregator::new(q);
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
fn drain_operator(op: &mut impl Operator) -> Result<(Vec<ResultBatch>, Moves, usize)> {
    let mut out = Vec::new();
    while let Some(batch) = op.next_batch()? {
        // Phase 64 (ISS-0037): collected output counts against the query memory pool.
        crate::budget::charge_result(&batch);
        crate::budget::check()?;
        out.push(batch);
    }
    Ok((out, op.moves(), op.batches_consumed()))
}

thread_local! {
    /// Rows the last ordered-index scan of this thread fetched (`Trace::rows_fetched`).
    static FETCHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn last_rows_fetched() -> usize {
    FETCHED.with(std::cell::Cell::get)
}

/// Runs a plan to a result set, with how its output columns were built. The plan must have been
/// made under `reader`'s definition of its table ([`run`] checks a retained plan;
/// [`execute_traced`] plans under the same snapshot).
fn run_counted(reader: &impl Reader, plan: &Plan) -> Result<(ResultSet, Moves, usize)> {
    FETCHED.with(|f| f.set(0));
    let layout = Layout(&plan.needed);
    let q = &plan.query;
    let input = scan(reader, plan)?;
    // Phase 64 (ISS-0037): a scan batch held whole counts against the query memory pool.
    if let Input::One(Some(batch)) = &input {
        crate::budget::charge_batch(batch);
        crate::budget::check()?;
    }
    let (out_batches, moves, batches) = if q.is_aggregate() {
        let _t = profile::timer(Phase::Aggregate);
        match input {
            Input::One(Some(batch)) => {
                profile::count(Counter::AggregateRows, batch.len() as u64);
                let (out, moves) = if plan.residual.is_some() {
                    let sel = select(plan.residual.as_ref(), &batch, &layout);
                    aggregate(q, &layout, &batch, &sel)?
                } else {
                    let mut a = Aggregator::new(q);
                    a.fold_all(&layout, &batch);
                    a.finish()?
                };
                (out.into_iter().collect(), moves, 1)
            }
            Input::One(None) => (Vec::new(), Moves::default(), 1),
            Input::Stream(stream) => {
                let mut a = Aggregator::new(q);
                let mut batches = 0;
                for batch in stream {
                    let batch = batch?;
                    batches += 1;
                    profile::count(Counter::AggregateRows, batch.len() as u64);
                    if plan.residual.is_some() {
                        let sel = select(plan.residual.as_ref(), &batch, &layout);
                        a.fold(&layout, &batch, &sel);
                    } else {
                        a.fold_all(&layout, &batch);
                    }
                    crate::budget::check()?;
                }
                let (out, moves) = a.finish()?;
                (out.into_iter().collect(), moves, batches.max(1))
            }
        }
    } else if q.order_by.is_empty() {
        let mut op = FilterProjectOp::new(input, plan);
        drain_operator(&mut op)?
    } else if let Some(k) = q.limit.filter(|&k| k > 0 && k <= TOP_K_MAX_LIMIT)
        && matches!(input, Input::Stream(_))
    {
        let mut op = TopKOp::new(input, plan, k);
        drain_operator(&mut op)?
    } else {
        let mut op = SortOp::new(input, plan);
        drain_operator(&mut op)?
    };
    Ok((
        ResultSet::new(q.output.clone(), out_batches),
        moves,
        batches,
    ))
}

/// Phase 62 (ISS-0034): runs a plain plan (no aggregate, no order) one output batch at a time
/// into `sink`, holding one scan batch alive (a hash join's streamed probe side). Checks the
/// plan's definition like [`run`].
pub(crate) fn run_each(
    reader: &impl Reader,
    plan: &Plan,
    mut sink: impl FnMut(ResultBatch) -> Result<()>,
) -> Result<()> {
    if reader.table_def(plan.table)? != plan.def {
        return Err(Error::SchemaChanged { table: plan.table });
    }
    debug_assert!(!plan.query.is_aggregate() && plan.query.order_by.is_empty());
    let input = scan(reader, plan)?;
    if let Input::One(Some(batch)) = &input {
        crate::budget::charge_batch(batch);
        crate::budget::check()?;
    }
    let mut op = FilterProjectOp::new(input, plan);
    while let Some(batch) = op.next_batch()? {
        if !batch.is_empty() {
            sink(batch)?;
        }
        crate::budget::check()?;
    }
    Ok(())
}

/// Runs `plan`'s scan and residual predicate, collecting only matching `RowId`s without
/// materializing projected output columns.
pub(crate) fn matching_row_ids(reader: &impl Reader, plan: &Plan) -> Result<Vec<RowId>> {
    if reader.table_def(plan.table)? != plan.def {
        return Err(Error::SchemaChanged { table: plan.table });
    }
    let layout = Layout(&plan.needed);
    let mut out = Vec::new();
    let mut consume = |batch: Batch| -> Result<()> {
        if batch.row_ids.is_empty() {
            return Ok(());
        }
        if plan.residual.is_some() {
            let sel = select(plan.residual.as_ref(), &batch, &layout);
            out.reserve(sel.len());
            for i in sel {
                out.push(batch.row_ids[i]);
            }
        } else {
            out.extend_from_slice(&batch.row_ids);
        }
        crate::budget::check()?;
        Ok(())
    };
    match scan(reader, plan)? {
        Input::One(Some(batch)) => {
            crate::budget::charge_batch(&batch);
            crate::budget::check()?;
            consume(batch)?;
        }
        Input::One(None) => {}
        Input::Stream(stream) => {
            for batch in stream {
                consume(batch?)?;
            }
        }
    }
    Ok(out)
}

/// Runs a plan to a result set (columnar; one batch per non-empty result today, not
/// guaranteed). A plan whose table's definition at `reader`'s snapshot differs from the one
/// it was made under (a column added, dropped or renamed since) returns `SchemaChanged`: its
/// column ids and types are bound to that definition (Phase 30a item 6); plan again.
pub fn run(reader: &impl Reader, plan: &Plan) -> Result<ResultSet> {
    if reader.table_def(plan.table)? != plan.def {
        return Err(Error::SchemaChanged { table: plan.table });
    }
    run_counted(reader, plan).map(|(r, _, _)| r)
}

/// Plans and runs a query; automatic selection falls back to the row store on `NotCovered`.
pub fn execute_traced(reader: &impl Reader, query: &Query) -> Result<(ResultSet, Trace)> {
    let plan = profile::timed(Phase::Plan, || plan(reader, query))?;
    let path = plan.scan.path();
    let trace = |path, fallback, m: Moves, batches| Trace {
        path,
        fallback,
        moved_columns: m.moved,
        gathered_columns: m.gathered,
        batches,
        rows_fetched: FETCHED.with(std::cell::Cell::get),
    };
    match run_counted(reader, &plan) {
        Err(Error::NotCovered { .. }) if !plan.forced && path != AccessPath::Row => {
            // The fallback's own path: the row store, or a column table's table-columns scan.
            let fallback = plan.on_rows()?;
            let (result, moves, batches) = run_counted(reader, &fallback)?;
            Ok((result, trace(fallback.scan.path(), true, moves, batches)))
        }
        other => other.map(|(r, moves, batches)| (r, trace(path, false, moves, batches))),
    }
}

/// Plans and runs a query. Invariant 1: every access path returns the same logical result
/// (`ResultSet` equality, ADR-0021: batch boundaries and text's physical form do not count).
pub fn execute(reader: &impl Reader, query: &Query) -> Result<ResultSet> {
    execute_traced(reader, query).map(|(r, _)| r)
}

#[cfg(test)]
#[path = "exec_kernel_tests.rs"]
mod kernel_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{avg, count_star, max, sum};
    use rizzdb_core::{ColumnDef, ColumnId, Dict, TableDef, TableId};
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
        use rand::{Rng, SeedableRng};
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
            aggregate(&b, &layout, &batch, &sel).unwrap()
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
