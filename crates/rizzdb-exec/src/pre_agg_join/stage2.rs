//! Stage-2 dimension lookup, streaming chunk adaptation, Top-N late materialization, and
//! re-aggregation output helpers for [`PreAggJoin`](super::PreAggJoin) (`ADR-0079`, `ADR-0080`).

use rizzdb_core::FoldMap;

use rizzdb_core::ast::Order;
use rizzdb_core::ctx::Reservation;
use rizzdb_core::query_memory::{columns_bytes, value_bytes};
use rizzdb_core::{Column, DataType, Error, Result, ResultBatch, SqlSetKey, Value};

use crate::expr::{Env, eval_row};
use crate::select::OUT_BATCH_ROWS;
use crate::spill::{AdaptiveChunker, RunSorter};
use crate::storage::{ScanFilters, Storage};

use super::{DimJoin, DimMap, PreAggJoin, REAGG_GROUP_BYTES, ReaggState};

const TOPN_STAGE2_BATCH_BYTES: usize = 256 * 1024;

/// Streams Stage-2 re-aggregation groups in `OUT_BATCH_ROWS` batches while keeping the group-table
/// [`Reservation`] alive until the final batch is emitted or the iterator is dropped (`ADR-0088`).
pub(super) fn stream_reagg_groups<'a>(
    out_types: &'a [DataType],
    gcount: usize,
    rc: &'a dyn rizzdb_core::ctx::Resources,
    groups: Vec<(Vec<Value>, Vec<ReaggState>)>,
    held: Reservation<'a>,
) -> Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> {
    let mut iter = groups.into_iter();
    Box::new(std::iter::from_fn(move || {
        let _keep_held = &held;
        let mut cols: Vec<Column> = out_types
            .iter()
            .map(|t| Column::with_capacity(*t, OUT_BATCH_ROWS))
            .collect();
        let mut count = 0usize;
        for (key, states) in iter.by_ref().take(OUT_BATCH_ROWS) {
            if let Err(e) = rc.check_cancel() {
                return Some(Err(e));
            }
            for (i, gv) in key.into_iter().enumerate() {
                if let Err(e) = cols[i].try_push(&gv) {
                    return Some(Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: e.to_string(),
                    }));
                }
            }
            let mut finish_mem = Reservation::new(rc);
            for (j, st) in states.into_iter().enumerate() {
                let v = match st.finish(&mut finish_mem) {
                    Ok(v) => v,
                    Err(e) => return Some(Err(e)),
                };
                if let Err(e) = cols[gcount + j].try_push(&v) {
                    return Some(Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: e.to_string(),
                    }));
                }
            }
            drop(finish_mem);
            count += 1;
        }
        if count == 0 {
            None
        } else {
            Some(Ok(ResultBatch::new(cols)))
        }
    }))
}

/// Scans a small/filtered dimension table once into an in-memory `HashMap<pk, dim_row>`.
/// Returns `Ok(None)` when `can_spill` is true and the dimension exceeds half the remaining
/// query budget or available headroom, leaving budget for Stage 1 and Stage 2.
pub(super) fn prescan_dim(
    dim: &DimJoin,
    env: &Env<'_>,
    storage: &dyn Storage,
    held: &mut Reservation<'_>,
    can_spill: bool,
) -> Result<Option<DimMap>> {
    let empty_filters = ScanFilters::default();
    let mut map: DimMap = FoldMap::with_seed(env.rc.hash_seed());
    let metered = env.rc.metered();
    let dim_cap = if metered && can_spill {
        env.rc.remaining_bytes().map(|rem| rem / 2)
    } else {
        None
    };
    let soft_rc = crate::ctx::SoftResources(env.rc);
    let flt_env = if can_spill {
        Env {
            rc: &soft_rc,
            ..env.clone()
        }
    } else {
        env.clone()
    };
    let mut dim_bytes = 0usize;
    for batch in storage.scan(dim.table, &dim.cols, &empty_filters)? {
        env.rc.check_cancel()?;
        let batch = batch?;
        let n = batch.row_ids.len();
        let batch_bytes = columns_bytes(&batch.columns, n);
        let headroom = batch_bytes
            .max(env.rc.scan_batch_headroom())
            .max(32 * 1024)
            .saturating_add(8192);
        for r in 0..n {
            let mut row = Vec::with_capacity(dim.cols.len());
            for c in &batch.columns {
                row.push(c.get(r));
            }
            if row[0] == Value::Null {
                continue;
            }
            if let Some(flt) = &dim.filter {
                let v = eval_row(flt, &row, &[], &flt_env)?;
                if !matches!(v, Value::Bool(true)) {
                    continue;
                }
            }
            if metered {
                let rb: usize = row.iter().map(value_bytes).sum();
                let bytes = REAGG_GROUP_BYTES + rb + value_bytes(&row[0]);
                if can_spill {
                    if dim_cap.is_some_and(|cap| dim_bytes.saturating_add(bytes) > cap)
                        || env
                            .rc
                            .remaining_bytes()
                            .is_some_and(|rem| rem < bytes.saturating_add(headroom))
                        || !held.try_grow(bytes)?
                    {
                        return Ok(None);
                    }
                    dim_bytes = dim_bytes.saturating_add(bytes);
                } else {
                    held.grow(bytes)?;
                }
            }
            map.insert(SqlSetKey(row[0].clone()), row);
        }
    }
    Ok(Some(map))
}

/// Extracts Stage-1 rows whose `0..dcount` foreign-key columns are all non-NULL.
pub(super) fn extract_non_null_fk_rows(batch: &ResultBatch, dcount: usize) -> Vec<Vec<Value>> {
    let len = batch.len();
    if len == 0 {
        return Vec::new();
    }
    let stage1_cols = batch.columns().len();
    let mut rows: Vec<Vec<Value>> = Vec::with_capacity(len);
    'row: for r in 0..len {
        let mut row = Vec::with_capacity(stage1_cols);
        for c in &batch.columns()[..dcount] {
            let fk = c.get(r);
            if fk == Value::Null {
                continue 'row;
            }
            row.push(fk);
        }
        for c in &batch.columns()[dcount..] {
            row.push(c.get(r));
        }
        rows.push(row);
    }
    rows
}

/// Extracts up to `max_rows` Stage-1 rows with non-NULL `0..dcount` foreign keys starting at
/// `start_row` in `batch`, returning the next unexamined row index in `batch`.
fn extract_non_null_fk_chunk(
    batch: &ResultBatch,
    dcount: usize,
    start_row: usize,
    max_rows: usize,
    out: &mut rizzdb_core::TrackedVec<Box<[Value]>>,
) -> Result<usize> {
    out.clear();
    let len = batch.len();
    let cols = batch.columns();
    let stage1_cols = cols.len();
    let mut r = start_row;
    while r < len && out.len() < max_rows {
        let mut row = Vec::with_capacity(stage1_cols);
        let mut has_null = false;
        for c in &cols[..dcount] {
            let fk = c.get(r);
            if fk == Value::Null {
                has_null = true;
                break;
            }
            row.push(fk);
        }
        r += 1;
        if has_null {
            continue;
        }
        for c in &cols[dcount..] {
            row.push(c.get(r - 1));
        }
        out.try_push(row.into_boxed_slice())?;
    }
    Ok(r)
}

enum DimChunkProbe {
    Batch(ResultBatch, usize),
    Empty,
    RetrySmaller,
}

/// Probes one slice of Stage-1 rows against dimension tables, reserving the returned batch on
/// `cur_batch_held`. When `can_retry` is true, runs inside a [`SpeculativeGuard`] so a
/// multi-row probe over unexpectedly wide rows asks the caller to halve `chunk_size` instead
/// of latching `MemoryBudgetExceeded`.
#[allow(clippy::too_many_arguments)]
fn probe_dim_chunk<'a, R: AsRef<[Value]>>(
    plan: &PreAggJoin,
    slice: &[R],
    stage1_cols: usize,
    prescanned: &[Option<DimMap>],
    max_emit: Option<usize>,
    can_retry: bool,
    observed_dim_row_bytes: &mut usize,
    cur_batch_held: &mut Reservation<'a>,
    env: &Env<'a>,
    storage: &dyn Storage,
) -> Result<DimChunkProbe> {
    let metered = env.rc.metered();
    let res = {
        let _spec = can_retry.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
        plan.probe_dim_rows(
            slice,
            stage1_cols,
            prescanned,
            max_emit,
            observed_dim_row_bytes,
            env,
            storage,
        )
    };
    match res {
        Ok(Some(rb)) => {
            let batch_bytes = estimate_batch_bytes(&rb);
            if metered {
                let grow_res = {
                    let _spec = can_retry.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
                    cur_batch_held.grow(batch_bytes)
                };
                if let Err(Error::MemoryBudgetExceeded { .. }) = grow_res
                    && can_retry
                {
                    return Ok(DimChunkProbe::RetrySmaller);
                }
                grow_res?;
            }
            Ok(DimChunkProbe::Batch(rb, batch_bytes))
        }
        Ok(None) => Ok(DimChunkProbe::Empty),
        Err(Error::MemoryBudgetExceeded { .. }) if can_retry => Ok(DimChunkProbe::RetrySmaller),
        Err(e) => Err(e),
    }
}

/// Streaming iterator joining Stage-1 pre-aggregated batches with dimensions using the shared
/// [`AdaptiveChunker`] for both prescanned and unprescanned dimensions.
pub(super) struct StreamingDimLookup<'a> {
    plan: &'a PreAggJoin,
    prescanned: Vec<Option<DimMap>>,
    _prescan_held: Reservation<'a>,
    cur_batch_held: Reservation<'a>,
    env: Env<'a>,
    storage: &'a dyn Storage,
    inner: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
    pending_batch: Option<ResultBatch>,
    pending_pos: usize,
    scratch_rows: rizzdb_core::TrackedVec<Box<[Value]>>,
    chunker: AdaptiveChunker,
    first_batch: Option<ResultBatch>,
    done: bool,
}

impl<'a> StreamingDimLookup<'a> {
    pub(super) fn new(
        plan: &'a PreAggJoin,
        prescanned: Vec<Option<DimMap>>,
        prescan_held: Reservation<'a>,
        env: Env<'a>,
        storage: &'a dyn Storage,
        inner: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
    ) -> Self {
        let rc = env.rc;
        let chunker = AdaptiveChunker::new(16, OUT_BATCH_ROWS, TOPN_STAGE2_BATCH_BYTES, rc);
        Self {
            plan,
            prescanned,
            _prescan_held: prescan_held,
            cur_batch_held: Reservation::new(rc),
            env,
            storage,
            inner,
            pending_batch: None,
            pending_pos: 0,
            scratch_rows: rizzdb_core::TrackedVec::new_query(rc.tracked_resources()),
            chunker,
            first_batch: None,
            done: false,
        }
    }

    /// Probes the first output batch while the caller's `SpeculativeGuard` is active so wide
    /// dimension rows (prescanned or unprescanned) can fall back cleanly to Grace hash join
    /// before any row is emitted.
    pub(super) fn prime_first_batch(&mut self) -> Result<()> {
        if let Some(batch) = self.next_inner()? {
            self.first_batch = Some(batch);
        }
        Ok(())
    }

    fn next_inner(&mut self) -> Result<Option<ResultBatch>> {
        self.cur_batch_held.clear();
        let dcount = self.plan.dims.len();
        let metered = self.env.rc.metered();
        loop {
            self.env.rc.check_cancel()?;
            let need_next = self
                .pending_batch
                .as_ref()
                .is_none_or(|b| self.pending_pos >= b.len());
            if need_next {
                self.pending_batch = None;
                self.pending_pos = 0;
                if self.done {
                    return Ok(None);
                }
                let Some(batch) = self.inner.next() else {
                    self.done = true;
                    return Ok(None);
                };
                let batch = batch?;
                if batch.is_empty() {
                    continue;
                }
                self.pending_batch = Some(batch);
            }
            let batch = self.pending_batch.as_ref().expect("loaded above");
            let stage1_cols = batch.columns().len();
            let target = self.chunker.chunk_size();
            let next_pos = extract_non_null_fk_chunk(
                batch,
                dcount,
                self.pending_pos,
                target,
                &mut self.scratch_rows,
            )?;
            if self.scratch_rows.is_empty() {
                self.pending_pos = next_pos;
                continue;
            }
            let take = self.scratch_rows.len();
            let can_retry = take > 1 && metered;
            match probe_dim_chunk(
                self.plan,
                &self.scratch_rows,
                stage1_cols,
                &self.prescanned,
                None,
                can_retry,
                self.chunker.observed_row_bytes_mut(),
                &mut self.cur_batch_held,
                &self.env,
                self.storage,
            ) {
                Ok(DimChunkProbe::Batch(out, batch_bytes)) => {
                    self.pending_pos = next_pos;
                    self.scratch_rows.clear();
                    self.chunker
                        .observe_batch(out.len(), batch_bytes, self.env.rc);
                    return Ok(Some(out));
                }
                Ok(DimChunkProbe::Empty) => {
                    self.pending_pos = next_pos;
                    self.scratch_rows.clear();
                    self.chunker.observe_empty(self.env.rc);
                }
                Ok(DimChunkProbe::RetrySmaller) => {
                    self.scratch_rows.clear();
                    self.chunker.halve_on_oom(take);
                }
                Err(e) => {
                    self.scratch_rows.clear();
                    self.done = true;
                    return Err(e);
                }
            }
        }
    }
}

impl Iterator for StreamingDimLookup<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(batch) = self.first_batch.take() {
            return Some(Ok(batch));
        }
        self.next_inner().transpose()
    }
}

pub(super) fn estimate_batch_bytes(batch: &ResultBatch) -> usize {
    let len = batch.len();
    columns_bytes(batch.columns(), len).saturating_add(len * 8)
}

pub(super) fn push_non_null_fk_batch(
    sorter: &mut RunSorter<'_>,
    batch: &ResultBatch,
) -> Result<()> {
    let fk_valid = batch.columns()[0].validity();
    if fk_valid.iter().all(|&v| v) {
        return sorter.push_batch(batch);
    }
    let keep: Vec<usize> = fk_valid
        .iter()
        .enumerate()
        .filter_map(|(i, &v)| v.then_some(i))
        .collect();
    if keep.is_empty() {
        return Ok(());
    }
    let filtered = ResultBatch::new(batch.columns().iter().map(|c| c.gather(&keep)).collect());
    sorter.push_batch(&filtered)
}

fn cmp_values_order(a: &Value, b: &Value, order: Order) -> std::cmp::Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
        (Value::Null, _) => {
            if order.nulls_first() {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            }
        }
        (_, Value::Null) => {
            if order.nulls_first() {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        }
        _ => {
            let o = a.cmp(b);
            if order.is_desc() { o.reverse() } else { o }
        }
    }
}

pub(super) enum TopNStage2Source<'a> {
    Spilled(crate::spill::SortedRowIter<'a>),
    SingleBatch {
        batch: ResultBatch,
        _held: Reservation<'a>,
        indices: Vec<u32>,
        start: usize,
        sort_specs: Vec<(usize, Order)>,
    },
    MultiBatch {
        buffered: Vec<ResultBatch>,
        _held: Reservation<'a>,
        indices: Vec<(u32, u32)>,
        start: usize,
        sort_specs: Vec<(usize, Order)>,
    },
}

pub(super) struct TopNStage2Iter<'a> {
    plan: &'a PreAggJoin,
    stage1_cols: usize,
    keep: usize,
    emitted: usize,
    chunker: AdaptiveChunker,
    env: Env<'a>,
    storage: &'a dyn Storage,
    source: TopNStage2Source<'a>,
    pending_rows: rizzdb_core::TrackedVec<Box<[Value]>>,
    pending_pos: usize,
    first_batch: Option<ResultBatch>,
    cur_batch_held: Reservation<'a>,
    done: bool,
}

impl<'a> TopNStage2Iter<'a> {
    pub(super) fn new(
        plan: &'a PreAggJoin,
        stage1_cols: usize,
        keep: usize,
        env: Env<'a>,
        storage: &'a dyn Storage,
        source: TopNStage2Source<'a>,
    ) -> Result<Self> {
        let rc = env.rc;
        let base_chunk = keep.clamp(1, 16);
        let chunker = AdaptiveChunker::new(base_chunk, OUT_BATCH_ROWS, TOPN_STAGE2_BATCH_BYTES, rc);
        let mut iter = Self {
            plan,
            stage1_cols,
            keep,
            emitted: 0,
            chunker,
            env,
            storage,
            source,
            pending_rows: rizzdb_core::TrackedVec::new_query(rc.tracked_resources()),
            pending_pos: 0,
            first_batch: None,
            cur_batch_held: Reservation::new(rc),
            done: false,
        };
        if let Some(batch) = iter.next_inner()? {
            iter.first_batch = Some(batch);
        }
        Ok(iter)
    }

    fn fill_chunk(&mut self) -> Result<bool> {
        self.pending_rows.clear();
        self.pending_pos = 0;
        let target = self.chunker.chunk_size();
        let stage1_cols = self.stage1_cols;
        match &mut self.source {
            TopNStage2Source::Spilled(sorted) => {
                for _ in 0..target {
                    match sorted.next() {
                        Some(Ok(row)) => self.pending_rows.try_push(row.into_boxed_slice())?,
                        Some(Err(e)) => return Err(e),
                        None => {
                            self.done = true;
                            break;
                        }
                    }
                }
            }
            TopNStage2Source::SingleBatch {
                batch,
                indices,
                start,
                sort_specs,
                ..
            } => {
                if *start >= indices.len() {
                    self.done = true;
                    return Ok(false);
                }
                let cols = batch.columns();
                let take = target.min(indices.len() - *start);
                let end = *start + take;
                let cmp = |&a: &u32, &b: &u32| -> std::cmp::Ordering {
                    for &(c, ord) in sort_specs.iter() {
                        let o =
                            crate::kernels::cmp_slots_order(&cols[c], a as usize, b as usize, ord);
                        if o != std::cmp::Ordering::Equal {
                            return o;
                        }
                    }
                    a.cmp(&b)
                };
                if end < indices.len() {
                    indices[*start..].select_nth_unstable_by(take - 1, cmp);
                }
                indices[*start..end].sort_unstable_by(cmp);
                for &idx in &indices[*start..end] {
                    let r = idx as usize;
                    let row: Box<[Value]> = cols[..stage1_cols].iter().map(|c| c.get(r)).collect();
                    self.pending_rows.try_push(row)?;
                }
                *start = end;
                if *start >= indices.len() {
                    self.done = true;
                }
            }
            TopNStage2Source::MultiBatch {
                buffered,
                indices,
                start,
                sort_specs,
                ..
            } => {
                if *start >= indices.len() {
                    self.done = true;
                    return Ok(false);
                }
                let take = target.min(indices.len() - *start);
                let end = *start + take;
                let cmp = |&(ba, ra): &(u32, u32), &(bb, rb): &(u32, u32)| -> std::cmp::Ordering {
                    for &(c, ord) in sort_specs.iter() {
                        let o = if ba == bb {
                            crate::kernels::cmp_slots_order(
                                &buffered[ba as usize].columns()[c],
                                ra as usize,
                                rb as usize,
                                ord,
                            )
                        } else {
                            let va = buffered[ba as usize].columns()[c].get(ra as usize);
                            let vb = buffered[bb as usize].columns()[c].get(rb as usize);
                            cmp_values_order(&va, &vb, ord)
                        };
                        if o != std::cmp::Ordering::Equal {
                            return o;
                        }
                    }
                    (ba, ra).cmp(&(bb, rb))
                };
                if end < indices.len() {
                    indices[*start..].select_nth_unstable_by(take - 1, cmp);
                }
                indices[*start..end].sort_unstable_by(cmp);
                for &(bi, ri) in &indices[*start..end] {
                    let cols = buffered[bi as usize].columns();
                    let row: Box<[Value]> = cols[..stage1_cols]
                        .iter()
                        .map(|c| c.get(ri as usize))
                        .collect();
                    self.pending_rows.try_push(row)?;
                }
                *start = end;
                if *start >= indices.len() {
                    self.done = true;
                }
            }
        }
        Ok(!self.pending_rows.is_empty())
    }

    fn next_inner(&mut self) -> Result<Option<ResultBatch>> {
        self.cur_batch_held.clear();
        let no_prescan: [Option<DimMap>; 1] = [None];
        let metered = self.env.rc.metered();
        while self.emitted < self.keep {
            self.env.rc.check_cancel()?;
            if self.pending_pos >= self.pending_rows.len() {
                if self.done {
                    return Ok(None);
                }
                if !self.fill_chunk()? {
                    return Ok(None);
                }
            }
            let avail = self.pending_rows.len() - self.pending_pos;
            let take = self.chunker.chunk_size().min(avail);
            let slice = &self.pending_rows[self.pending_pos..self.pending_pos + take];
            let need = self.keep - self.emitted;
            let can_retry = take > 1 && metered;
            match probe_dim_chunk(
                self.plan,
                slice,
                self.stage1_cols,
                &no_prescan,
                Some(need),
                can_retry,
                self.chunker.observed_row_bytes_mut(),
                &mut self.cur_batch_held,
                &self.env,
                self.storage,
            ) {
                Ok(DimChunkProbe::Batch(rb, batch_bytes)) => {
                    self.pending_pos += take;
                    self.emitted += rb.len();
                    self.chunker
                        .observe_batch(rb.len(), batch_bytes, self.env.rc);
                    return Ok(Some(rb));
                }
                Ok(DimChunkProbe::Empty) => {
                    self.pending_pos += take;
                    self.chunker.observe_empty(self.env.rc);
                }
                Ok(DimChunkProbe::RetrySmaller) => {
                    self.chunker.halve_on_oom(take);
                }
                Err(e) => {
                    self.done = true;
                    return Err(e);
                }
            }
        }
        Ok(None)
    }
}

impl Iterator for TopNStage2Iter<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(batch) = self.first_batch.take() {
            return Some(Ok(batch));
        }
        self.next_inner().transpose()
    }
}
