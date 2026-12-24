//! Functional-dependency pre-aggregation pushdown and late primary-key lookup (`ADR-0079`).
//!
//! For an `INNER JOIN` between a `fact` input and a single-column primary-key `dim` table on
//! `dim.pk = fact.fk`, where `GROUP BY` contains `dim.pk` (or `fact.fk`), every other `GROUP BY`
//! expression depends only on `dim` (hence is functionally determined by `dim.pk`), and every
//! aggregate depends only on `fact`:
//!
//! 1. **Stage 1 (compact pre-aggregation):** aggregate `fact` by the single key `fact.fk`,
//!    preserving full aggregate semantics (including `FILTER`, `DISTINCT`, `ORDER BY`, and
//!    spilling via `Aggregate`).
//! 2. **Stage 2 (late PK lookup):**
//!    - When `LIMIT` is present and both `HAVING` and `ORDER BY` depend only on `dim.pk` /
//!      `fact.fk` and aggregate outputs, filter by `HAVING`, order the compact `(fk, aggs...)`
//!      rows via `RunSorter` (spilling cleanly under tight memory budgets; `ADR-0080`), probe
//!      `dim` in small batches via `Storage::pk_points`, and stop as soon as `offset + limit`
//!      matching `dim` rows are found.
//!    - Otherwise, stream Stage-1 batches and look up `dim` rows via `Storage::pk_points` when
//!      cost-effective (`fact` no larger than `dim`).

use std::collections::HashMap;
use std::sync::Arc;

use rizzdb_core::ast::{AggFunc, CmpOp, Order};
use rizzdb_core::ctx::Reservation;
use rizzdb_core::profile::{self, Phase};
use rizzdb_core::query_memory::{columns_bytes, value_bytes};
use rizzdb_core::{
    Column, ColumnId, DataType, Error, Result, ResultBatch, SqlSetKey, TableDef, TableId, Value,
};
use rizzdb_sql::{
    AggregatePlan, BindScope, BoundFrom, BoundOrderTarget, BoundSelect, ColumnBinding, JoinKind,
    PlanAgg, ScopeId, SlotId, TypedExpr,
};

use crate::agg::AggState;
use crate::aggregate::{self, Aggregate};
use crate::expr::{Env, eval_row};
use crate::select::{OUT_BATCH_ROWS, walk};
use crate::spill::RunSorter;
use crate::storage::Storage;

/// Maximum `offset + limit` for unconditional Top-N late PK lookup.
const TOPN_LATE_LOOKUP_MAX_KEEP: usize = 4_096;
/// Maximum dimension table size for star-schema pre-aggregation pushdown (aggregating a much
/// larger fact table by `fact.fk` before probing `dim` by PK).
const STAR_SCHEMA_MAX_DIM_ROWS: u64 = 65_536;
/// Minimum `fact_rows / dim_rows` fan-in ratio to prefer star-schema pre-aggregation when
/// `fact` is larger than `dim`.
const STAR_SCHEMA_MIN_FANIN: u64 = 4;
/// Fixed per-group overhead charged in Stage-2 re-aggregation.
const REAGG_GROUP_BYTES: usize = 96;

/// Planned pre-aggregation pushdown with late dimension primary-key lookup.
#[derive(Clone, Debug)]
pub(crate) struct PreAggJoin {
    /// Stage 1: single-key aggregation over `fact` outputting `[fk, agg_0, ..., agg_{m-1}]`.
    pub(crate) fact_agg: Aggregate,
    /// Optional base table ID of `fact`, for runtime row-estimate cost check in non-Top-N mode.
    fact_table: Option<TableId>,
    /// Dimension base table resolved via `Storage::pk_points`.
    dim_table: TableId,
    dim_def: Arc<TableDef>,
    dim_pk_col: ColumnId,
    /// Columns fetched from `dim` via `pk_points`; `dim_cols[0]` is always `dim_pk_col`.
    dim_cols: Vec<ColumnId>,
    /// Residual `WHERE` predicate over `dim` alone (slots remapped to `0..dim_cols.len()`).
    dim_filter: Option<TypedExpr>,
    /// Group output expressions evaluated over `dim_cols` (slots remapped to `0..dim_cols.len()`).
    dim_groups: Vec<TypedExpr>,
    /// Output column types `[groups..., aggs...]`, matching the enclosing [`Aggregate`].
    out_types: Vec<DataType>,
    /// Optional Top-N early-stop plan when `ORDER BY` + `HAVING` depend only on Stage-1 columns.
    top_n: Option<TopNPlan>,
    /// Stage-2 algebraic combiners when `GROUP BY` omits `dim.pk` / `fact.fk`, so distinct
    /// dimension PKs that map to the same `dim_groups` key are merged after probing `dim`.
    reagg_ops: Option<Vec<AggFunc>>,
}

/// Stage-2 Top-N early-stop metadata over Stage-1 `[fk, agg_0, ..., agg_{m-1}]` columns.
#[derive(Clone, Debug)]
struct TopNPlan {
    /// `offset + limit` verified `dim` matches needed before stopping.
    keep: usize,
    /// Optional `HAVING` predicate remapped to Stage-1 columns `[0 = fk, 1.. = aggs]`.
    pre_having: Option<TypedExpr>,
    /// `ORDER BY` expressions remapped to Stage-1 columns `[0 = fk, 1.. = aggs]`.
    order_exprs: Vec<(TypedExpr, Order)>,
}

impl PreAggJoin {
    /// Attempts to plan functional-dependency or two-stage star-schema pre-aggregation pushdown
    /// for `s` and `ap`.
    pub(crate) fn plan(
        s: &BoundSelect,
        ap: &AggregatePlan,
        out_types: &[DataType],
    ) -> Option<Self> {
        if !s.ctes.is_empty()
            || !s.unions.is_empty()
            || !s.outer_refs.is_empty()
            || s.joins.len() != 1
            || ap.groups.is_empty()
        {
            return None;
        }
        let join = &s.joins[0];
        if join.kind != JoinKind::Inner {
            return None;
        }
        let left_from = s.from.as_ref()?;
        let right_from = &join.right;
        let left_w = from_width(left_from)?;
        let right_w = from_width(right_from)?;
        if left_w + right_w != s.input_scope.entries.len() {
            return None;
        }

        // Collect all ON and WHERE conjuncts (equivalent for INNER JOIN).
        let mut all_conjuncts = Vec::new();
        if let Some(on) = &join.on {
            split_and(on, &mut all_conjuncts);
        }
        if let Some(flt) = &s.filter {
            split_and(flt, &mut all_conjuncts);
        }

        // Try `dim = right, fact = left` first (standard `fact JOIN dim`), then `dim = left, fact = right`.
        try_plan_oriented(
            s,
            ap,
            out_types,
            left_from,
            0,
            left_w,
            right_from,
            left_w,
            right_w,
            &all_conjuncts,
        )
        .or_else(|| {
            try_plan_oriented(
                s,
                ap,
                out_types,
                right_from,
                left_w,
                right_w,
                left_from,
                0,
                left_w,
                &all_conjuncts,
            )
        })
    }

    /// Whether runtime row estimates justify executing via `PreAggJoin` rather than standard
    /// hash join + hash aggregate.
    pub(crate) fn should_use(&self, storage: &dyn Storage) -> bool {
        if let Some(tn) = &self.top_n
            && tn.keep <= TOPN_LATE_LOOKUP_MAX_KEEP
        {
            return true;
        }
        let Some(dim_rows) = storage.table_rows_estimate(self.dim_table) else {
            return false;
        };
        let fact_rows = self
            .fact_table
            .and_then(|t| storage.table_rows_estimate(t))
            .unwrap_or(dim_rows);
        if dim_rows == 0 {
            return false;
        }
        if fact_rows <= dim_rows {
            return true;
        }
        self.dim_filter.is_none()
            && dim_rows <= STAR_SCHEMA_MAX_DIM_ROWS
            && fact_rows >= dim_rows.saturating_mul(STAR_SCHEMA_MIN_FANIN)
    }

    /// Pushes `EXPLAIN` lines for this pre-aggregation join (`ADR-0086`).
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let pk_name = &self.dim_def.columns[self.dim_pk_col.index()].name;
        let top = match &self.top_n {
            Some(tn) => format!(" top_n={}", tn.keep),
            None => String::new(),
        };
        let reagg = if self.reagg_ops.is_some() {
            " reagg"
        } else {
            ""
        };
        out.push(format!(
            "PreAggJoin {} on=({pk_name}){top}{reagg}",
            self.dim_def.name
        ));
        out.nest(|out| self.fact_agg.explain(env, storage, out))
    }

    /// Numbers parameter scans inside the nested Stage-1 aggregation.
    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        self.fact_agg.number_scans(next);
    }

    /// Executes Stage 1 pre-aggregation and Stage 2 late PK lookup (with optional algebraic
    /// re-aggregation when `GROUP BY` omits `dim.pk`).
    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        if let Some(tn) = &self.top_n {
            return self.run_top_n(tn, env, storage);
        }
        if let Some(combiners) = &self.reagg_ops {
            return self.run_reagg(combiners, env, storage);
        }
        let iter = self.fact_agg.fold(env, storage)?;
        Ok(Box::new(StreamingDimLookup {
            plan: self,
            env,
            storage,
            inner: iter,
        }))
    }

    /// Stage-2 dimension PK lookup followed by algebraic re-aggregation for queries whose
    /// `GROUP BY` depends on non-PK `dim` columns (e.g. `GROUP BY c.name`).
    fn run_reagg<'a>(
        &'a self,
        combiners: &[AggFunc],
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut held = Reservation::new(env.rc);
        let metered = env.rc.metered();
        let gcount = self.dim_groups.len();
        let mut index: HashMap<Vec<SqlSetKey>, usize> = HashMap::new();
        let mut groups: Vec<(Vec<Value>, Vec<AggState>)> = Vec::new();

        for batch in self.fact_agg.fold(env, storage)? {
            env.rc.check_cancel()?;
            let batch = batch?;
            let Some(probed) = self.probe_dim_batch(&batch, &env, storage)? else {
                continue;
            };
            let _t = profile::timer(Phase::Aggregate);
            let cols = probed.columns();
            for r in 0..probed.len() {
                let key: Vec<Value> = cols[..gcount].iter().map(|c| c.get(r)).collect();
                if key.iter().any(|v| matches!(v, Value::Json(_))) {
                    return Err(Error::InvalidQuery {
                        message: "GROUP BY on Json".into(),
                    });
                }
                let set: Vec<SqlSetKey> = key.iter().cloned().map(SqlSetKey).collect();
                let gid = match index.get(&set) {
                    Some(&g) => g,
                    None => {
                        if metered {
                            let kb: usize = key.iter().map(value_bytes).sum();
                            let bytes = REAGG_GROUP_BYTES + kb * 2 + combiners.len() * 64;
                            held.grow(bytes)?;
                        }
                        let states: Vec<AggState> =
                            combiners.iter().copied().map(AggState::new).collect();
                        let g = groups.len();
                        index.insert(set, g);
                        groups.push((key, states));
                        g
                    }
                };
                for (state, col) in groups[gid].1.iter_mut().zip(&cols[gcount..]) {
                    state.push(col.get(r), &mut held)?;
                }
            }
        }

        if groups.is_empty() {
            return Ok(Box::new(std::iter::empty()));
        }
        let mut out_batches = Vec::with_capacity(groups.len().div_ceil(OUT_BATCH_ROWS));
        let mut iter = groups.into_iter();
        loop {
            let mut cols: Vec<Column> = self
                .out_types
                .iter()
                .map(|t| Column::with_capacity(*t, OUT_BATCH_ROWS))
                .collect();
            let mut count = 0usize;
            for (key, states) in iter.by_ref().take(OUT_BATCH_ROWS) {
                env.rc.check_cancel()?;
                for (i, gv) in key.into_iter().enumerate() {
                    cols[i]
                        .try_push(&gv)
                        .map_err(|message| Error::InvalidQuery { message })?;
                }
                for (j, st) in states.into_iter().enumerate() {
                    let v = st.finish()?;
                    cols[gcount + j]
                        .try_push(&v)
                        .map_err(|message| Error::InvalidQuery { message })?;
                }
                count += 1;
            }
            if count == 0 {
                break;
            }
            out_batches.push(ResultBatch::new(cols));
        }
        Ok(Box::new(out_batches.into_iter().map(Ok)))
    }

    /// Stage 2 with Top-N early stop: order compact Stage-1 rows by `ORDER BY`, probe `dim` via
    /// `pk_points` in small batches, and stop once `tn.keep` matching `dim` rows are collected.
    ///
    /// When Stage-1 batches fit in memory without exhausting the statement memory budget, uses
    /// columnar partial selection (`select_nth_unstable_by` + `cmp_slots_order`) so only the
    /// probed Top-N chunk is materialized; under tight memory budgets, spills via `RunSorter`.
    fn run_top_n<'a>(
        &'a self,
        tn: &TopNPlan,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        if tn.keep == 0 {
            return Ok(Box::new(std::iter::empty()));
        }
        let stage1_cols = self.fact_agg.types().len();
        let mut sort_specs: Vec<(usize, Order)> = Vec::with_capacity(tn.order_exprs.len());
        let mut computed_orders: Vec<&TypedExpr> = Vec::new();
        for (expr, ord) in &tn.order_exprs {
            if let TypedExpr::Column(b) = expr
                && b.depth == 0
                && b.slot.0 < stage1_cols
            {
                sort_specs.push((b.slot.0, *ord));
            } else {
                let col_idx = stage1_cols + computed_orders.len();
                computed_orders.push(expr);
                sort_specs.push((col_idx, *ord));
            }
        }
        let needs_row_eval = tn.pre_having.is_some() || !computed_orders.is_empty();

        let mut buffered: Vec<ResultBatch> = Vec::new();
        let mut buffered_held = Reservation::new(env.rc);
        let mut sorter: Option<RunSorter<'a>> = None;
        let mut row_vals: Vec<Value> = if needs_row_eval {
            vec![Value::Null; stage1_cols]
        } else {
            Vec::new()
        };

        for batch in self.fact_agg.fold(env, storage)? {
            env.rc.check_cancel()?;
            let batch = batch?;
            let len = batch.len();
            if len == 0 {
                continue;
            }
            let _t = profile::timer(Phase::Aggregate);
            let prepared = if !needs_row_eval {
                batch
            } else {
                let mut key_cols: Vec<Column> = computed_orders
                    .iter()
                    .map(|e| {
                        Column::with_capacity(
                            e.describe_data_type().unwrap_or(DataType::Int64),
                            len,
                        )
                    })
                    .collect();
                let mut keep_indices = Vec::with_capacity(len);
                for r in 0..len {
                    let fk = batch.columns()[0].get(r);
                    if fk == Value::Null {
                        continue;
                    }
                    row_vals[0] = fk;
                    for (c, slot) in batch.columns()[1..].iter().zip(&mut row_vals[1..]) {
                        *slot = c.get(r);
                    }
                    if let Some(having) = &tn.pre_having {
                        let v = eval_row(having, &row_vals, &[], &env)?;
                        if !matches!(v, Value::Bool(true)) {
                            continue;
                        }
                    }
                    for (expr, col) in computed_orders.iter().zip(&mut key_cols) {
                        let kv = eval_row(expr, &row_vals, &[], &env)?;
                        col.try_push(&kv)
                            .map_err(|message| Error::InvalidQuery { message })?;
                    }
                    keep_indices.push(r);
                }
                if keep_indices.is_empty() {
                    continue;
                }
                let mut combined_cols: Vec<Column> = if keep_indices.len() == len {
                    batch.into_columns()
                } else {
                    batch
                        .columns()
                        .iter()
                        .map(|c| c.gather(&keep_indices))
                        .collect()
                };
                combined_cols.extend(key_cols);
                ResultBatch::new(combined_cols)
            };

            if let Some(s) = &mut sorter {
                push_non_null_fk_batch(s, &prepared)?;
                continue;
            }
            let batch_bytes = if env.rc.metered() {
                estimate_batch_bytes(&prepared)
            } else {
                0
            };
            let headroom_ok = !env.rc.metered()
                || (buffered_held.try_grow(batch_bytes)?
                    && env.rc.remaining_bytes().is_none_or(|rem| {
                        rem >= env.rc.scan_batch_headroom().saturating_add(8192)
                    }));
            if headroom_ok {
                buffered.push(prepared);
            } else {
                drop(buffered_held);
                buffered_held = Reservation::new(env.rc);
                let mut s = RunSorter::new(sort_specs.clone(), env.rc, storage);
                for prev in buffered.drain(..) {
                    push_non_null_fk_batch(&mut s, &prev)?;
                }
                push_non_null_fk_batch(&mut s, &prepared)?;
                sorter = Some(s);
            }
        }

        if let Some(s) = sorter {
            let mut sorted = s.finish()?;
            let mut out_batches: Vec<ResultBatch> = Vec::new();
            let mut emitted = 0usize;
            let mut chunk_size = tn.keep.clamp(16, 256);
            let mut chunk: Vec<Vec<Value>> = Vec::with_capacity(chunk_size);
            let mut finished = false;
            while !finished && emitted < tn.keep {
                env.rc.check_cancel()?;
                chunk.clear();
                for _ in 0..chunk_size {
                    match sorted.next() {
                        Some(Ok(row)) => chunk.push(row),
                        Some(Err(e)) => return Err(e),
                        None => {
                            finished = true;
                            break;
                        }
                    }
                }
                if chunk.is_empty() {
                    break;
                }
                let need = tn.keep - emitted;
                if let Some(rb) =
                    self.probe_dim_rows(&chunk, stage1_cols, Some(need), &env, storage)?
                {
                    emitted += rb.len();
                    out_batches.push(rb);
                }
                chunk_size = (chunk_size * 2).min(OUT_BATCH_ROWS);
            }
            return Ok(Box::new(out_batches.into_iter().map(Ok)));
        }

        // Fast in-memory columnar partial-selection path (zero per-row `Vec<Value>` allocations
        // and O(N) selection instead of O(N log N) full sort).
        let mut out_batches: Vec<ResultBatch> = Vec::new();
        let mut emitted = 0usize;
        let mut chunk_size = tn.keep.clamp(16, 256);
        let mut chunk: Vec<Vec<Value>> = Vec::with_capacity(chunk_size);
        if buffered.len() == 1 {
            let batch = &buffered[0];
            let cols = batch.columns();
            let fk_valid = cols[0].validity();
            let mut indices: Vec<u32> = if fk_valid.iter().all(|&v| v) {
                (0..batch.len() as u32).collect()
            } else {
                fk_valid
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &v)| v.then_some(i as u32))
                    .collect()
            };
            let cmp = |&a: &u32, &b: &u32| -> std::cmp::Ordering {
                for &(c, ord) in &sort_specs {
                    let o = crate::kernels::cmp_slots_order(&cols[c], a as usize, b as usize, ord);
                    if o != std::cmp::Ordering::Equal {
                        return o;
                    }
                }
                a.cmp(&b)
            };
            let mut start = 0usize;
            while start < indices.len() && emitted < tn.keep {
                env.rc.check_cancel()?;
                let take = chunk_size.min(indices.len() - start);
                let end = start + take;
                if end < indices.len() {
                    indices[start..].select_nth_unstable_by(take - 1, cmp);
                }
                indices[start..end].sort_unstable_by(cmp);
                chunk.clear();
                for &idx in &indices[start..end] {
                    let r = idx as usize;
                    chunk.push(cols[..stage1_cols].iter().map(|c| c.get(r)).collect());
                }
                let need = tn.keep - emitted;
                if let Some(rb) =
                    self.probe_dim_rows(&chunk, stage1_cols, Some(need), &env, storage)?
                {
                    emitted += rb.len();
                    out_batches.push(rb);
                }
                start = end;
                chunk_size = (chunk_size * 2).min(OUT_BATCH_ROWS);
            }
        } else if !buffered.is_empty() {
            let total: usize = buffered.iter().map(ResultBatch::len).sum();
            let mut indices: Vec<(u32, u32)> = Vec::with_capacity(total);
            for (bi, b) in buffered.iter().enumerate() {
                for (ri, &v) in b.columns()[0].validity().iter().enumerate() {
                    if v {
                        indices.push((bi as u32, ri as u32));
                    }
                }
            }
            let cmp = |&(ba, ra): &(u32, u32), &(bb, rb): &(u32, u32)| -> std::cmp::Ordering {
                for &(c, ord) in &sort_specs {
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
            let mut start = 0usize;
            while start < indices.len() && emitted < tn.keep {
                env.rc.check_cancel()?;
                let take = chunk_size.min(indices.len() - start);
                let end = start + take;
                if end < indices.len() {
                    indices[start..].select_nth_unstable_by(take - 1, cmp);
                }
                indices[start..end].sort_unstable_by(cmp);
                chunk.clear();
                for &(bi, ri) in &indices[start..end] {
                    let cols = buffered[bi as usize].columns();
                    chunk.push(
                        cols[..stage1_cols]
                            .iter()
                            .map(|c| c.get(ri as usize))
                            .collect(),
                    );
                }
                let need = tn.keep - emitted;
                if let Some(rb) =
                    self.probe_dim_rows(&chunk, stage1_cols, Some(need), &env, storage)?
                {
                    emitted += rb.len();
                    out_batches.push(rb);
                }
                start = end;
                chunk_size = (chunk_size * 2).min(OUT_BATCH_ROWS);
            }
        }
        drop(buffered_held);
        Ok(Box::new(out_batches.into_iter().map(Ok)))
    }

    /// Probes `dim_table` for the primary keys in `rows` (where `row[0]` is `fk` and
    /// `row[1..stage1_cols]` are the aggregates), evaluates `dim_filter` and `dim_groups`, and
    /// builds a `ResultBatch` of `[groups..., aggs...]`, stopping after `max_emit` rows if set.
    fn probe_dim_rows(
        &self,
        rows: &[Vec<Value>],
        stage1_cols: usize,
        max_emit: Option<usize>,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<ResultBatch>> {
        let fks: Vec<Value> = rows.iter().map(|r| r[0].clone()).collect();
        let dim_batch = storage.pk_points(self.dim_table, &fks, &self.dim_cols)?;
        if dim_batch.row_ids.is_empty() {
            return Ok(None);
        }
        let dim_len = dim_batch.row_ids.len();
        let mut dim_map: HashMap<SqlSetKey, Vec<Value>> = HashMap::with_capacity(dim_len);
        let mut dim_row: Vec<Value> = vec![Value::Null; self.dim_cols.len()];
        for r in 0..dim_len {
            for (c, slot) in dim_batch.columns.iter().zip(&mut dim_row) {
                *slot = c.get(r);
            }
            if let Some(flt) = &self.dim_filter {
                let v = eval_row(flt, &dim_row, &[], env)?;
                if !matches!(v, Value::Bool(true)) {
                    continue;
                }
            }
            let mut gvals = Vec::with_capacity(self.dim_groups.len());
            for g in &self.dim_groups {
                gvals.push(eval_row(g, &dim_row, &[], env)?);
            }
            dim_map.insert(SqlSetKey(dim_row[0].clone()), gvals);
        }
        if dim_map.is_empty() {
            return Ok(None);
        }
        let cap = max_emit.map_or(rows.len(), |m| m.min(rows.len()));
        let mut out_cols: Vec<Column> = self
            .out_types
            .iter()
            .map(|t| Column::with_capacity(*t, cap))
            .collect();
        let gcount = self.dim_groups.len();
        let mut count = 0usize;
        for row in rows {
            if max_emit.is_some_and(|m| count >= m) {
                break;
            }
            let Some(gvals) = dim_map.get(&SqlSetKey(row[0].clone())) else {
                continue;
            };
            for (i, gv) in gvals.iter().enumerate() {
                out_cols[i]
                    .try_push(gv)
                    .map_err(|message| Error::InvalidQuery { message })?;
            }
            for (j, av) in row[1..stage1_cols].iter().enumerate() {
                out_cols[gcount + j]
                    .try_push(av)
                    .map_err(|message| Error::InvalidQuery { message })?;
            }
            count += 1;
        }
        if count == 0 {
            Ok(None)
        } else {
            Ok(Some(ResultBatch::new(out_cols)))
        }
    }

    /// Streaming Stage-2 lookup for one Stage-1 `ResultBatch` (non-Top-N path).
    fn probe_dim_batch(
        &self,
        batch: &ResultBatch,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<ResultBatch>> {
        let len = batch.len();
        if len == 0 {
            return Ok(None);
        }
        let stage1_cols = batch.columns().len();
        let mut rows: Vec<Vec<Value>> = Vec::with_capacity(len);
        for r in 0..len {
            let fk = batch.columns()[0].get(r);
            if fk == Value::Null {
                continue;
            }
            let mut row = Vec::with_capacity(stage1_cols);
            row.push(fk);
            for c in &batch.columns()[1..] {
                row.push(c.get(r));
            }
            rows.push(row);
        }
        if rows.is_empty() {
            return Ok(None);
        }
        self.probe_dim_rows(&rows, stage1_cols, None, env, storage)
    }
}

/// Streaming iterator joining Stage-1 pre-aggregated batches with `dim` via `Storage::pk_points`.
struct StreamingDimLookup<'a> {
    plan: &'a PreAggJoin,
    env: Env<'a>,
    storage: &'a dyn Storage,
    inner: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>,
}

impl Iterator for StreamingDimLookup<'_> {
    type Item = Result<ResultBatch>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Err(e) = self.env.rc.check_cancel() {
                return Some(Err(e));
            }
            let batch = match self.inner.next()? {
                Ok(b) => b,
                Err(e) => return Some(Err(e)),
            };
            match self.plan.probe_dim_batch(&batch, &self.env, self.storage) {
                Ok(Some(out)) => return Some(Ok(out)),
                Ok(None) => {}
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_plan_oriented(
    s: &BoundSelect,
    ap: &AggregatePlan,
    out_types: &[DataType],
    fact_from: &BoundFrom,
    fact_base: usize,
    fact_w: usize,
    dim_from: &BoundFrom,
    dim_base: usize,
    dim_w: usize,
    all_conjuncts: &[&TypedExpr],
) -> Option<PreAggJoin> {
    let BoundFrom::Table {
        table_id: dim_table,
        def: dim_def,
        ..
    } = dim_from
    else {
        return None;
    };
    if dim_def.primary_key.len() != 1 {
        return None;
    }
    let dim_pk_col = dim_def.primary_key[0];
    let dim_live: Vec<ColumnId> = dim_def.live_columns().map(|(id, _)| id).collect();
    let dim_pk_local = dim_live.iter().position(|c| *c == dim_pk_col)?;
    let dim_pk_global = dim_base + dim_pk_local;
    let dim_pk_dt = dim_def.columns[dim_pk_col.index()].data_type;
    if !dim_pk_dt.is_key_type() || matches!(dim_pk_dt, DataType::Float32 | DataType::Float64) {
        return None;
    }

    let in_fact = |slot: usize| slot >= fact_base && slot < fact_base + fact_w;
    let in_dim = |slot: usize| slot >= dim_base && slot < dim_base + dim_w;

    // Partition conjuncts into equi-join on `dim.pk = fact.fk`, fact-only, and dim-only.
    let mut fact_fk_global: Option<usize> = None;
    let mut fact_preds: Vec<TypedExpr> = Vec::new();
    let mut dim_preds: Vec<TypedExpr> = Vec::new();
    for &c in all_conjuncts {
        if has_subquery_or_volatile_or_fts(c) {
            return None;
        }
        let mut refs = Vec::new();
        collect_depth0_slots(c, &mut refs);
        let touches_fact = refs.iter().any(|&x| in_fact(x));
        let touches_dim = refs.iter().any(|&x| in_dim(x));
        if touches_fact && touches_dim {
            let (lhs_s, rhs_s) = match c {
                TypedExpr::Cmp {
                    op: CmpOp::Eq,
                    lhs,
                    rhs,
                } => match (lhs.as_ref(), rhs.as_ref()) {
                    (TypedExpr::Column(a), TypedExpr::Column(b))
                        if a.depth == 0 && b.depth == 0 && a.data_type == b.data_type =>
                    {
                        (a.slot.0, b.slot.0)
                    }
                    _ => return None,
                },
                _ => return None,
            };
            let fk = if lhs_s == dim_pk_global && in_fact(rhs_s) {
                rhs_s
            } else if rhs_s == dim_pk_global && in_fact(lhs_s) {
                lhs_s
            } else {
                return None;
            };
            match fact_fk_global {
                None => fact_fk_global = Some(fk),
                Some(prev) if prev == fk => {}
                Some(_) => return None,
            }
        } else if touches_dim {
            dim_preds.push(c.clone());
        } else {
            fact_preds.push(c.clone());
        }
    }
    let fact_fk_global = fact_fk_global?;
    let fact_fk_local = fact_fk_global - fact_base;
    let fact_fk_dt = s.input_scope.entries.get(fact_fk_global)?.binding.data_type;
    if fact_fk_dt != dim_pk_dt {
        return None;
    }

    // Check GROUP BY: every group expr must depend only on `dim` slots (or `fact.fk`, which equals
    // `dim.pk`). When `dim.pk` / `fact.fk` is absent from `GROUP BY`, Stage 2 re-aggregates
    // matching `dim_groups` rows using algebraic combiners.
    let mut pk_group_positions: Vec<usize> = Vec::new();
    for (gi, g) in ap.groups.iter().enumerate() {
        if has_subquery_or_volatile_or_fts(g) {
            return None;
        }
        if let TypedExpr::Column(b) = g
            && b.depth == 0
            && (b.slot.0 == dim_pk_global || b.slot.0 == fact_fk_global)
        {
            pk_group_positions.push(gi);
        }
        let mut refs = Vec::new();
        collect_depth0_slots(g, &mut refs);
        if !refs.iter().all(|&x| in_dim(x) || x == fact_fk_global) {
            return None;
        }
    }
    let reagg_ops = if pk_group_positions.is_empty() {
        Some(
            ap.aggs
                .iter()
                .map(stage2_combiner)
                .collect::<Option<Vec<_>>>()?,
        )
    } else {
        None
    };

    // Check aggregates: every expression in every aggregate must reference only `fact` slots.
    let mut remapped_aggs: Vec<PlanAgg> = Vec::with_capacity(ap.aggs.len());
    for agg in &ap.aggs {
        if !agg_refs_only_fact(agg, &in_fact) {
            return None;
        }
        remapped_aggs.push(remap_agg(agg, fact_base));
    }

    // Collect needed `dim` columns (always putting `dim_pk_col` at slot 0).
    let mut dim_cols: Vec<ColumnId> = vec![dim_pk_col];
    let mut dim_col_pos = |col: ColumnId| -> usize {
        dim_cols.iter().position(|c| *c == col).unwrap_or_else(|| {
            dim_cols.push(col);
            dim_cols.len() - 1
        })
    };
    let mut map_dim_expr = |e: &TypedExpr| -> Option<TypedExpr> {
        let mut out = e.clone();
        let mut ok = true;
        remap_dim_in_place(
            &mut out,
            dim_base,
            fact_fk_global,
            &dim_live,
            &mut dim_col_pos,
            &mut ok,
        );
        ok.then_some(out)
    };
    let mut dim_groups = Vec::with_capacity(ap.groups.len());
    for g in &ap.groups {
        dim_groups.push(map_dim_expr(g)?);
    }
    let dim_filter = if dim_preds.is_empty() {
        None
    } else {
        let mut mapped = Vec::with_capacity(dim_preds.len());
        for p in &dim_preds {
            mapped.push(map_dim_expr(p)?);
        }
        combine_and(mapped)
    };

    // Build Stage-1 `BoundSelect` over `fact` alone.
    let mut fact_filter_preds: Vec<TypedExpr> = fact_preds
        .into_iter()
        .map(|p| shift_slots(p, fact_base))
        .collect();
    let fact_fk_expr = TypedExpr::Column(ColumnBinding {
        scope: ScopeId(0),
        slot: SlotId(fact_fk_local),
        depth: 0,
        data_type: fact_fk_dt,
    });
    let fk_nullable = match fact_from {
        BoundFrom::Table { def, .. } => def
            .live_columns()
            .nth(fact_fk_local)
            .is_none_or(|(_, c)| c.nullable),
        _ => true,
    };
    if fk_nullable {
        fact_filter_preds.push(TypedExpr::Not(Box::new(TypedExpr::IsNull(Box::new(
            fact_fk_expr.clone(),
        )))));
    }
    let mut fact_scope = BindScope::new(ScopeId(0));
    fact_scope.entries = s.input_scope.entries[fact_base..fact_base + fact_w].to_vec();
    let fact_select = BoundSelect {
        input_scope: fact_scope,
        ctes: Vec::new(),
        distinct: false,
        from: Some(fact_from.clone()),
        joins: Vec::new(),
        filter: combine_and(fact_filter_preds),
        group_by: Vec::new(),
        having: None,
        projections: Vec::new(),
        output_schema: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_expr: None,
        offset_expr: None,
        wildcard: false,
        unions: Vec::new(),
        outer_refs: Vec::new(),
        locking: Vec::new(),
    };
    let fact_agg = aggregate::plan_from_parts(&fact_select, vec![fact_fk_expr], remapped_aggs)?;
    let fact_table = match fact_from {
        BoundFrom::Table { table_id, .. } => Some(*table_id),
        _ => None,
    };

    // Check optional Top-N early stop when `dim.pk` is in `GROUP BY` (no Stage-2 re-aggregation),
    // LIMIT is constant, and HAVING + ORDER BY depend only on `pk_group_positions` and aggregates.
    let top_n = if reagg_ops.is_none() {
        plan_top_n(s, ap, &pk_group_positions)
    } else {
        None
    };

    Some(PreAggJoin {
        fact_agg,
        fact_table,
        dim_table: *dim_table,
        dim_def: Arc::clone(dim_def),
        dim_pk_col,
        dim_cols,
        dim_filter,
        dim_groups,
        out_types: out_types.to_vec(),
        top_n,
        reagg_ops,
    })
}

/// Returns the Stage-2 algebraic combiner for a non-`DISTINCT`, unordered aggregate when Stage 1
/// pre-aggregates by `fact.fk` and Stage 2 re-aggregates by non-PK `dim` columns.
fn stage2_combiner(agg: &PlanAgg) -> Option<AggFunc> {
    match agg {
        PlanAgg::Std(AggFunc::Count, _, _, obs) if obs.is_empty() => Some(AggFunc::Sum),
        PlanAgg::Std(AggFunc::Sum, _, _, obs) if obs.is_empty() => Some(AggFunc::Sum),
        PlanAgg::Std(AggFunc::Min, _, _, obs) if obs.is_empty() => Some(AggFunc::Min),
        PlanAgg::Std(AggFunc::Max, _, _, obs) if obs.is_empty() => Some(AggFunc::Max),
        PlanAgg::Std(AggFunc::BoolAnd, _, _, obs) if obs.is_empty() => Some(AggFunc::BoolAnd),
        PlanAgg::Std(AggFunc::BoolOr, _, _, obs) if obs.is_empty() => Some(AggFunc::BoolOr),
        _ => None,
    }
}

fn plan_top_n(
    s: &BoundSelect,
    ap: &AggregatePlan,
    pk_group_positions: &[usize],
) -> Option<TopNPlan> {
    let limit = s.limit?;
    if s.distinct || s.limit_expr.is_some() || s.offset_expr.is_some() || ap.order_by.is_empty() {
        return None;
    }
    let keep = s.offset.unwrap_or(0).saturating_add(limit);
    let gcount = ap.groups.len();
    let map_stage1_slot = |slot: usize| -> Option<usize> {
        if pk_group_positions.contains(&slot) {
            Some(0)
        } else if slot >= gcount {
            Some(1 + (slot - gcount))
        } else {
            None
        }
    };
    let remap_stage1 = |e: &TypedExpr| -> Option<TypedExpr> {
        if has_subquery_or_volatile_or_fts(e) {
            return None;
        }
        let mut out = e.clone();
        let mut ok = true;
        remap_slots_checked(&mut out, &map_stage1_slot, &mut ok);
        ok.then_some(out)
    };
    let pre_having = match &ap.having {
        Some(h) => Some(remap_stage1(h)?),
        None => None,
    };
    let mut order_exprs = Vec::with_capacity(ap.order_by.len());
    for o in &ap.order_by {
        let expr = match &o.target {
            BoundOrderTarget::OutputSlot(slot) => &ap.items.get(slot.0)?.1,
            BoundOrderTarget::Expr(e) => e,
        };
        order_exprs.push((remap_stage1(expr)?, o.order));
    }
    Some(TopNPlan {
        keep,
        pre_having,
        order_exprs,
    })
}

fn from_width(from: &BoundFrom) -> Option<usize> {
    match from {
        BoundFrom::Table { def, .. } => Some(def.live_columns().count()),
        BoundFrom::Subquery { columns, .. } | BoundFrom::CteRef { columns, .. } => {
            Some(columns.len())
        }
        BoundFrom::TableFunc { .. } | BoundFrom::Virtual { .. } => None,
    }
}

fn split_and<'e>(e: &'e TypedExpr, out: &mut Vec<&'e TypedExpr>) {
    if let TypedExpr::And(a, b) = e {
        split_and(a, out);
        split_and(b, out);
    } else {
        out.push(e);
    }
}

fn combine_and(items: Vec<TypedExpr>) -> Option<TypedExpr> {
    items
        .into_iter()
        .reduce(|a, b| TypedExpr::And(Box::new(a), Box::new(b)))
}

fn collect_depth0_slots(e: &TypedExpr, out: &mut Vec<usize>) {
    walk(e, |n| {
        if let TypedExpr::Column(b) = n
            && b.depth == 0
        {
            out.push(b.slot.0);
        }
    });
}

fn has_subquery_or_volatile_or_fts(e: &TypedExpr) -> bool {
    const VOLATILE: &[&str] = &[
        "NEXTVAL",
        "SETVAL",
        "CURRVAL",
        "LASTVAL",
        "RANDOM",
        "GEN_RANDOM_UUID",
    ];
    let mut bad = false;
    walk(e, |n| match n {
        TypedExpr::ScalarSubquery { .. }
        | TypedExpr::ArraySubquery { .. }
        | TypedExpr::Exists { .. }
        | TypedExpr::InSubquery { .. }
        | TypedExpr::Window { .. } => bad = true,
        TypedExpr::Func { name, .. }
            if crate::fts::is_fts(name)
                || VOLATILE.iter().any(|v| v.eq_ignore_ascii_case(name)) =>
        {
            bad = true;
        }
        _ => {}
    });
    bad
}

fn agg_refs_only_fact(agg: &PlanAgg, in_fact: &dyn Fn(usize) -> bool) -> bool {
    let check = |e: &TypedExpr| -> bool {
        if has_subquery_or_volatile_or_fts(e) {
            return false;
        }
        let mut refs = Vec::new();
        collect_depth0_slots(e, &mut refs);
        refs.iter().all(|&x| in_fact(x))
    };
    match agg {
        PlanAgg::Std(_, arg, flt, obs) => {
            arg.as_ref().is_none_or(check)
                && flt.as_ref().is_none_or(check)
                && obs.iter().all(|o| check(&o.expr))
        }
        PlanAgg::StringAgg {
            expr,
            delim,
            filter,
            order_by,
            ..
        } => {
            check(expr)
                && check(delim)
                && filter.as_ref().is_none_or(check)
                && order_by.iter().all(|o| check(&o.expr))
        }
    }
}

fn shift_slots(mut e: TypedExpr, base: usize) -> TypedExpr {
    shift_in_place(&mut e, base);
    e
}

fn shift_in_place(e: &mut TypedExpr, base: usize) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        b.slot = SlotId(b.slot.0 - base);
    }
    e.for_each_child_mut(|c| shift_in_place(c, base));
}

fn remap_agg(agg: &PlanAgg, fact_base: usize) -> PlanAgg {
    match agg {
        PlanAgg::Std(func, arg, flt, obs) => PlanAgg::Std(
            *func,
            arg.clone().map(|e| shift_slots(e, fact_base)),
            flt.clone().map(|e| shift_slots(e, fact_base)),
            obs.iter()
                .map(|o| rizzdb_sql::BoundWindowOrder {
                    expr: shift_slots(o.expr.clone(), fact_base),
                    order: o.order,
                })
                .collect(),
        ),
        PlanAgg::StringAgg {
            expr,
            delim,
            distinct,
            filter,
            order_by,
        } => PlanAgg::StringAgg {
            expr: shift_slots(expr.clone(), fact_base),
            delim: shift_slots(delim.clone(), fact_base),
            distinct: *distinct,
            filter: filter.clone().map(|e| shift_slots(e, fact_base)),
            order_by: order_by
                .iter()
                .map(|o| rizzdb_sql::BoundWindowOrder {
                    expr: shift_slots(o.expr.clone(), fact_base),
                    order: o.order,
                })
                .collect(),
        },
    }
}

fn remap_dim_in_place(
    e: &mut TypedExpr,
    dim_base: usize,
    fact_fk_global: usize,
    dim_live: &[ColumnId],
    dim_col_pos: &mut dyn FnMut(ColumnId) -> usize,
    ok: &mut bool,
) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        if b.slot.0 == fact_fk_global {
            b.slot = SlotId(0);
        } else if let Some(local) = b.slot.0.checked_sub(dim_base)
            && let Some(&col) = dim_live.get(local)
        {
            b.slot = SlotId(dim_col_pos(col));
        } else {
            *ok = false;
        }
    }
    e.for_each_child_mut(|c| {
        remap_dim_in_place(c, dim_base, fact_fk_global, dim_live, dim_col_pos, ok);
    });
}

fn remap_slots_checked(e: &mut TypedExpr, map: &dyn Fn(usize) -> Option<usize>, ok: &mut bool) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        match map(b.slot.0) {
            Some(pos) => b.slot = SlotId(pos),
            None => *ok = false,
        }
    }
    e.for_each_child_mut(|c| remap_slots_checked(c, map, ok));
}

fn estimate_batch_bytes(batch: &ResultBatch) -> usize {
    let len = batch.len();
    columns_bytes(batch.columns(), len).saturating_add(len * 8)
}

fn push_non_null_fk_batch(sorter: &mut RunSorter<'_>, batch: &ResultBatch) -> Result<()> {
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
