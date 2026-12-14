//! Pull-based streaming physical operators:
//!
//! - [`FilterProjectOp`]: streams batches through residual filter evaluation, column projection
//!   and optional `LIMIT` (without `ORDER BY`), holding one input batch at a time and stopping
//!   upstream pulls as soon as the limit is satisfied.
//! - [`TopKOp`]: streaming bounded `O(k)` heap for `ORDER BY … LIMIT k`, comparing incoming
//!   rows directly against the heap's worst key without allocating `Value`s for rejected rows,
//!   holding one input batch at a time and preserving exact `RowId` tie-breaking.
//! - [`SortOp`]: single-pass sort for `ORDER BY` without a small `LIMIT`.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use rizzdb_core::profile::{self, Counter, Phase};
use rizzdb_core::{Batch, Column, ColumnVec, Physical, Result, ResultBatch, RowId, Value};

use crate::budget::{ExecCtx, VecAllocExt as _};
use crate::coop::CooperativeInput;
use crate::exec::{Moves, append_selected, emit, project};
use crate::kernels::{Layout, select};
use crate::plan::Plan;
use crate::{BoundQuery, Order};

/// Maximum `LIMIT k` for which [`TopKOp`] is preferred over full [`SortOp`].
pub(crate) const TOP_K_MAX_LIMIT: usize = 4_096;

/// Pull-based physical operator yielding [`ResultBatch`]es.
pub(crate) trait Operator {
    /// Pulls the next non-empty output batch (`None` at end of stream).
    fn next_batch(&mut self) -> Result<Option<ResultBatch>>;
    /// Accumulated column move/gather counts.
    fn moves(&self) -> Moves;
    /// Number of scan batches consumed from upstream.
    fn batches_consumed(&self) -> usize;
}

/// Streaming `Filter → Project → (optional Limit)` operator for un-ordered non-aggregate queries.
///
/// Holds at most one input batch alive at a time and emits each batch directly into `ResultSet`
/// without concatenating batches.
pub(crate) struct FilterProjectOp<'r> {
    input: CooperativeInput<'r>,
    plan: &'r Plan,
    ctx: ExecCtx,
    positions: Vec<usize>,
    remaining: Option<usize>,
    moves: Moves,
    batches: usize,
}

impl<'r> FilterProjectOp<'r> {
    pub(crate) fn new(input: CooperativeInput<'r>, plan: &'r Plan, ctx: ExecCtx) -> Self {
        let layout = Layout(&plan.needed);
        let positions = plan
            .query
            .select
            .iter()
            .map(|c| layout.position(*c))
            .collect();
        Self {
            input,
            plan,
            ctx,
            positions,
            remaining: plan.query.limit,
            moves: Moves::default(),
            batches: 0,
        }
    }
}

impl Operator for FilterProjectOp<'_> {
    fn next_batch(&mut self) -> Result<Option<ResultBatch>> {
        let _t = profile::timer(Phase::FilterProject);
        let layout = Layout(&self.plan.needed);
        loop {
            self.ctx.check_cancel()?;
            if self.remaining == Some(0) {
                return Ok(None);
            }
            let Some(batch) = self.input.next_batch()? else {
                return Ok(None);
            };
            self.batches += 1;
            let mut sel = select(self.plan.residual.as_ref(), &batch, &layout)?;
            if sel.is_empty() {
                continue;
            }
            if let Some(rem) = &mut self.remaining {
                if sel.len() > *rem {
                    sel.truncate(*rem);
                }
                *rem -= sel.len();
            }
            let len = batch.len();
            let (out, m) = emit(batch.columns, len, &self.positions, &sel);
            self.moves.moved += m.moved;
            self.moves.gathered += m.gathered;
            if let Some(rb) = out {
                return Ok(Some(rb));
            }
        }
    }

    fn moves(&self) -> Moves {
        self.moves
    }

    fn batches_consumed(&self) -> usize {
        self.batches.max(1)
    }
}

/// Compares `col[row]` against `val` under `order` (`ASC`/`DESC` and `NULLS FIRST`/`NULLS LAST`)
/// without allocating a `Value` for `col[row]`.
fn cmp_slot_value_order(col: &Column, row: usize, val: &Value, order: Order) -> Ordering {
    let valid = col.validity()[row];
    let val_null = *val == Value::Null;
    match (valid, val_null) {
        (false, true) => return Ordering::Equal,
        (false, false) => {
            return if order.nulls_first() {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        (true, true) => {
            return if order.nulls_first() {
                Ordering::Greater
            } else {
                Ordering::Less
            };
        }
        (true, false) => {}
    }
    let ord = match (col.data(), val.physical_for(col.data_type())) {
        (ColumnVec::Int64(v), Physical::I64(x)) => v[row].cmp(&x),
        (ColumnVec::Int128(v), Physical::I128(x)) => v[row].cmp(&x),
        _ => match (col.data(), val) {
            (ColumnVec::Float64(v), Value::Float64(x)) => v[row].cmp(x),
            (ColumnVec::Bool(v), Value::Bool(x)) => v[row].cmp(x),
            (ColumnVec::Text(v), Value::Text(x)) => v[row].as_ref().cmp(x.as_ref()),
            (ColumnVec::Dict(d), Value::Text(x)) => d.string(d.codes[row]).as_ref().cmp(x.as_ref()),
            _ => col.get(row).cmp(val),
        },
    };
    if order.is_desc() { ord.reverse() } else { ord }
}

/// An entry in [`TopKOp`]'s bounded max-heap: the *worst* entry compares greatest so it sits
/// at the top of `BinaryHeap`.
struct TopKEntry {
    sort_keys: Vec<Value>,
    dirs: Vec<Order>,
    row_id: RowId,
    values: Vec<Value>,
}

impl PartialEq for TopKEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for TopKEntry {}

impl PartialOrd for TopKEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TopKEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        for ((a, b), dir) in self.sort_keys.iter().zip(&other.sort_keys).zip(&self.dirs) {
            let o = dir.cmp_values(a, b);
            if o != Ordering::Equal {
                return o;
            }
        }
        // Tie-breaker: smaller RowId comes first (larger RowId is worse / higher in max-heap).
        self.row_id.cmp(&other.row_id)
    }
}

/// Streaming bounded Top-K operator for `ORDER BY … LIMIT k` (`0 < k <= TOP_K_MAX_LIMIT`).
///
/// Holds at most one input batch at a time and at most `k` output rows in memory.
pub(crate) struct TopKOp<'r> {
    input: CooperativeInput<'r>,
    plan: &'r Plan,
    ctx: ExecCtx,
    k: usize,
    done: bool,
    moves: Moves,
    batches: usize,
}

impl<'r> TopKOp<'r> {
    pub(crate) fn new(input: CooperativeInput<'r>, plan: &'r Plan, k: usize, ctx: ExecCtx) -> Self {
        Self {
            input,
            plan,
            ctx,
            k,
            done: false,
            moves: Moves::default(),
            batches: 0,
        }
    }
}

impl Operator for TopKOp<'_> {
    fn next_batch(&mut self) -> Result<Option<ResultBatch>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        let _t = profile::timer(Phase::Sort);

        let q = &self.plan.query;
        let layout = Layout(&self.plan.needed);
        let positions: Vec<usize> = q.select.iter().map(|c| layout.position(*c)).collect();
        let sort_cols: Vec<(usize, Order)> = q
            .order_by
            .iter()
            .map(|&(out_pos, dir)| (positions[out_pos], dir))
            .collect();
        let dirs: Vec<Order> = sort_cols.iter().map(|&(_, d)| d).collect();

        let mut heap: BinaryHeap<TopKEntry> = BinaryHeap::with_capacity(self.k + 1);
        let mut heap_bytes: usize = 0;
        let mut heap_guard = self.ctx.budget_guard();
        // The worst kept row's first key, when the heap is full and the key is an integer.
        let mut bound: Option<i64> = None;

        while let Some(batch) = self.input.next_batch()? {
            self.ctx.check_cancel()?;
            self.batches += 1;
            let sel = select(self.plan.residual.as_ref(), &batch, &layout)?;
            profile::count(Counter::SortRows, sel.len() as u64);
            // The first key as integers, for the bound below.
            let first = &batch.columns[sort_cols[0].0];
            let (ints, valid) = match first.data() {
                ColumnVec::Int64(v) => (Some(v.as_slice()), first.validity()),
                _ => (None, first.validity()),
            };
            let desc = sort_cols[0].1.is_desc();
            // With the heap full: the rows whose first key is not beyond the worst kept one,
            // found in one pass without a branch a row (most rows of a long input are
            // beyond it). The bound only tightens while the batch is taken, so these are
            // all that can enter.
            let mut may_guard = self.ctx.budget_guard();
            let sel = match (ints, bound) {
                (Some(v), Some(w)) if heap.len() == self.k => {
                    let mut may = Vec::new();
                    may.try_reserve_budgeted(sel.len(), &mut may_guard)?;
                    may.resize(sel.len(), 0);
                    let mut n = 0;
                    for &r in &sel {
                        may[n] = r;
                        let beyond = valid[r] && (if desc { v[r] < w } else { v[r] > w });
                        n += usize::from(!beyond);
                    }
                    may.truncate(n);
                    may
                }
                _ => sel,
            };
            let metered = self.ctx.metered();
            for &r in &sel {
                let row_id = batch.row_ids[r];
                let mut evicted_bytes = 0usize;
                if heap.len() == self.k {
                    // A row whose first key is beyond the worst kept one is rejected by one
                    // comparison of integers (most rows of a long input).
                    if let (Some(v), Some(w)) = (ints, bound)
                        && valid[r]
                        && (if desc { v[r] < w } else { v[r] > w })
                    {
                        continue;
                    }
                    let worst = heap.peek().expect("non-empty heap");
                    let mut ord = Ordering::Equal;
                    for (&(col_pos, dir), worst_key) in sort_cols.iter().zip(&worst.sort_keys) {
                        let o = cmp_slot_value_order(&batch.columns[col_pos], r, worst_key, dir);
                        if o != Ordering::Equal {
                            ord = o;
                            break;
                        }
                    }
                    if ord == Ordering::Equal {
                        ord = row_id.cmp(&worst.row_id);
                    }
                    // Incoming row is worse than or equal to current worst: reject without allocating.
                    if ord != Ordering::Less {
                        continue;
                    }
                    if let Some(old) = heap.pop()
                        && metered
                    {
                        evicted_bytes = crate::budget::row_values_bytes(&old.values)
                            .saturating_add(crate::budget::row_values_bytes(&old.sort_keys));
                    }
                }
                let sort_keys: Vec<Value> = sort_cols
                    .iter()
                    .map(|&(col_pos, _)| batch.columns[col_pos].get(r))
                    .collect();
                let values: Vec<Value> =
                    positions.iter().map(|&p| batch.columns[p].get(r)).collect();
                if metered {
                    let entry_bytes = crate::budget::row_values_bytes(&values)
                        .saturating_add(crate::budget::row_values_bytes(&sort_keys));
                    if entry_bytes >= evicted_bytes {
                        let delta = entry_bytes - evicted_bytes;
                        heap_guard.reserve(delta)?;
                        heap_bytes = heap_bytes.saturating_add(delta);
                    } else {
                        let freed = evicted_bytes - entry_bytes;
                        heap_bytes = heap_bytes.saturating_sub(freed);
                        heap_guard.release(freed);
                    }
                }
                heap.push(TopKEntry {
                    sort_keys,
                    dirs: dirs.clone(),
                    row_id,
                    values,
                });
                if heap.len() == self.k {
                    let worst = heap.peek().expect("non-empty heap");
                    bound = match worst.sort_keys[0].physical() {
                        Physical::I64(x) => Some(x),
                        _ => None,
                    };
                }
            }
        }
        let _ = heap_bytes;

        if heap.is_empty() {
            return Ok(None);
        }

        let sorted = heap.into_sorted_vec();
        let mut columns: Vec<Column> = q
            .output
            .iter()
            .map(|(_, dt)| Column::with_capacity(*dt, sorted.len()))
            .collect();
        for entry in &sorted {
            for (col, val) in columns.iter_mut().zip(&entry.values) {
                col.push(val);
            }
        }
        drop(sorted);
        drop(heap_guard);
        let n = u32::try_from(columns.len()).expect("output columns fit in u32");
        self.moves = Moves {
            moved: 0,
            gathered: n,
        };
        Ok(Some(ResultBatch::new(columns)))
    }

    fn moves(&self) -> Moves {
        self.moves
    }

    fn batches_consumed(&self) -> usize {
        self.batches.max(1)
    }
}

/// Full sort operator for `ORDER BY` without a small `LIMIT`.
pub(crate) struct SortOp<'r> {
    input: CooperativeInput<'r>,
    plan: &'r Plan,
    ctx: ExecCtx,
    done: bool,
    moves: Moves,
    batches: usize,
}

impl<'r> SortOp<'r> {
    pub(crate) fn new(input: CooperativeInput<'r>, plan: &'r Plan, ctx: ExecCtx) -> Self {
        Self {
            input,
            plan,
            ctx,
            done: false,
            moves: Moves::default(),
            batches: 0,
        }
    }
}

impl Operator for SortOp<'_> {
    fn next_batch(&mut self) -> Result<Option<ResultBatch>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        let _t = profile::timer(Phase::Sort);

        enum Acc {
            Empty,
            One(Batch, Vec<usize>),
            Many(Batch),
        }

        let layout = Layout(&self.plan.needed);
        let q: &BoundQuery = &self.plan.query;
        let mut acc = Acc::Empty;

        while let Some(batch) = self.input.next_batch()? {
            self.batches += 1;
            // The sort keeps its whole input.
            self.ctx.charge_batch(&batch);
            self.ctx.check()?;
            let sel = select(self.plan.residual.as_ref(), &batch, &layout)?;
            profile::count(Counter::SortRows, sel.len() as u64);
            acc = match std::mem::replace(&mut acc, Acc::Empty) {
                Acc::Empty => Acc::One(batch, sel),
                Acc::One(first, first_sel) => {
                    let mut out = Batch {
                        row_ids: Vec::new(),
                        columns: first
                            .columns
                            .iter()
                            .map(|c| Column::empty(c.data_type()))
                            .collect(),
                    };
                    append_selected(&mut out, &first, &first_sel);
                    append_selected(&mut out, &batch, &sel);
                    Acc::Many(out)
                }
                Acc::Many(mut out) => {
                    append_selected(&mut out, &batch, &sel);
                    Acc::Many(out)
                }
            };
        }

        let (out, moves) = match acc {
            Acc::Empty => (None, Moves::default()),
            Acc::One(batch, sel) => project(batch, &layout, q, sel),
            Acc::Many(out) => {
                let sel = (0..out.row_ids.len()).collect();
                project(out, &layout, q, sel)
            }
        };
        self.moves = moves;
        Ok(out)
    }

    fn moves(&self) -> Moves {
        self.moves
    }

    fn batches_consumed(&self) -> usize {
        self.batches.max(1)
    }
}
