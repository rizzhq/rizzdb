//! Functional-dependency and star-schema pre-aggregation pushdown with late dimension lookup
//! (`ADR-0079`).
//!
//! For an `INNER JOIN` star centered on a `fact` input joined to one or more single-column
//! primary-key dimension tables `dim_0, ..., dim_{d-1}` on `dim_j.pk = fact.fk_j`, where every
//! `GROUP BY` expression depends only on dimension columns (or `fact.fk_j`) and every aggregate
//! depends only on `fact`:
//!
//! 1. **Stage 1 (compact pre-aggregation):** aggregate `fact` by `[fact.fk_0, ..., fact.fk_{d-1}]`,
//!    preserving full aggregate semantics (including `FILTER`, `DISTINCT`, `ORDER BY`, and
//!    spilling via `Aggregate`). When `GROUP BY` omits any dimension PK, algebraic aggregates
//!    (`COUNT`, `SUM`, `AVG` via `(SUM, COUNT)`, `MIN`, `MAX`, `BOOL_AND`, `BOOL_OR`) are
//!    partially aggregated in Stage 1 and combined in Stage 2.
//! 2. **Small/filtered dimension pre-scan & semi-join pushdown:** when a small dimension carries a
//!    `WHERE` filter (or fits within the small-dimension pre-scan cap), scan it once into an
//!    in-memory PK map; short-circuit immediately if empty, and push selective surviving PK sets
//!    (`<= 1,024`) into Stage 1 via `Aggregate::fold_keyed`.
//! 3. **Stage 2 (dimension lookup / Top-N / algebraic re-aggregation):**
//!    - Single-dimension PK-preserving Top-N (`LIMIT` with `HAVING`/`ORDER BY` over Stage-1
//!      columns): select/sort compact `(fk, aggs...)` rows (spilling via `RunSorter` under tight
//!      memory budgets; `ADR-0080`), probe `dim` via `Storage::pk_points` in small batches, and
//!      stop as soon as `offset + limit` matches are found.
//!    - Non-PK `GROUP BY`: probe all dimensions (in-memory pre-scan map or batched `pk_points`)
//!      and re-aggregate colliding groups via `Stage2Agg` (`AggState` / `AvgAcc::push_partial`).
//!    - PK-preserving streaming: probe dimensions per Stage-1 batch and stream results.

use std::collections::HashMap;
use std::sync::Arc;

use rizzdb_core::ast::{AggFunc, CmpOp, Order};
use rizzdb_core::ctx::Reservation;
use rizzdb_core::profile::{self, Phase};
use rizzdb_core::query_memory::{columns_bytes, value_bytes};
use rizzdb_core::{
    AvgAcc, Column, ColumnId, DataType, Error, Result, ResultBatch, SqlSetKey, TableDef, TableId,
    Value,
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
use crate::storage::{ScanFilters, Storage};

/// Maximum `offset + limit` for unconditional Top-N late PK lookup.
const TOPN_LATE_LOOKUP_MAX_KEEP: usize = 4_096;
/// Maximum dimension-product cardinality for star-schema pre-aggregation pushdown.
const STAR_SCHEMA_MAX_DIM_ROWS: u64 = 65_536;
/// Minimum `fact_rows / dim_product` fan-in ratio to prefer star-schema pre-aggregation when
/// `fact` is larger than the dimension space.
const STAR_SCHEMA_MIN_FANIN: u64 = 4;
/// Dimension tables at or below this row estimate are pre-scanned once into an in-memory PK map
/// (even without a `dim_filter`) instead of issuing `pk_points` calls per Stage-1 batch.
const SMALL_DIM_PRESCAN_ROWS: u64 = 4_096;
/// Maximum surviving filtered-dimension PKs pushed into Stage 1 via `Aggregate::fold_keyed`.
const SEMI_JOIN_MAX_KEYS: usize = 1_024;
/// Fixed per-group overhead charged in Stage-2 re-aggregation / dimension pre-scan maps.
const REAGG_GROUP_BYTES: usize = 96;

/// One dimension table in a star-schema [`PreAggJoin`].
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct DimJoin {
    table: TableId,
    def: Arc<TableDef>,
    pk_col: ColumnId,
    /// Slot index of `fact`'s foreign key column (in `fact`'s local live-column space).
    fact_fk_local: usize,
    /// Columns fetched from `dim`; `cols[0]` is always `pk_col`.
    cols: Vec<ColumnId>,
    /// Residual `WHERE` predicate over this dimension alone (slots remapped to `0..cols.len()`).
    filter: Option<TypedExpr>,
}

/// Stage-2 algebraic re-aggregation specification for one output aggregate column.
#[derive(Clone, Debug)]
enum Stage2Agg {
    /// Standard algebraic combiner reading Stage-1 aggregate offset `stage1_col` (after the `d`
    /// foreign-key columns).
    Combine { func: AggFunc, stage1_col: usize },
    /// `AVG(expr)` decomposed into Stage-1 `SUM` (`sum_col`) and `COUNT` (`count_col`), combined
    /// via [`AvgAcc::push_partial`] and finalized with `input_type`.
    Avg {
        sum_col: usize,
        count_col: usize,
        input_type: Option<DataType>,
    },
}

/// Runtime Stage-2 accumulator state for [`Stage2Agg`].
enum ReaggState {
    Std(AggState),
    Avg {
        acc: AvgAcc,
        input: Option<DataType>,
    },
}

impl ReaggState {
    fn new(spec: &Stage2Agg) -> Self {
        match spec {
            Stage2Agg::Combine { func, .. } => Self::Std(AggState::new(*func)),
            Stage2Agg::Avg { input_type, .. } => Self::Avg {
                acc: AvgAcc::default(),
                input: *input_type,
            },
        }
    }

    fn finish(self) -> Result<Value> {
        match self {
            Self::Std(s) => s.finish(),
            Self::Avg { acc, input } => acc.finish(input),
        }
    }
}

/// Planned pre-aggregation pushdown with late dimension lookup.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct PreAggJoin {
    /// Stage 1: aggregation over `fact` grouped by `[fk_0, ..., fk_{d-1}]`, outputting
    /// `[fk_0, ..., fk_{d-1}, stage1_agg_0, ...]`.
    pub(crate) fact_agg: Aggregate,
    /// Optional base table ID of `fact`, for runtime row-estimate cost check and semi-join pushdown.
    fact_table: Option<TableId>,
    /// One or more dimension tables joined to `fact` via `dim_j.pk = fact.fk_j`.
    dims: Vec<DimJoin>,
    /// Group output expressions evaluated over the concatenated dimension tuple
    /// `[dim_0.cols..., dim_1.cols..., ...]`.
    dim_groups: Vec<TypedExpr>,
    /// Output column types `[groups..., aggs...]`, matching the enclosing [`Aggregate`].
    out_types: Vec<DataType>,
    /// Optional Top-N early-stop plan (single-dim, PK-preserving, constant `LIMIT`).
    top_n: Option<TopNPlan>,
    /// Stage-2 algebraic combiners when `GROUP BY` omits at least one `dim_j.pk` / `fact.fk_j`.
    reagg: Option<Vec<Stage2Agg>>,
}

/// Stage-2 Top-N early-stop metadata over Stage-1 `[fk, agg_0, ..., agg_{m-1}]` columns.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct TopNPlan {
    /// `offset + limit` verified `dim` matches needed before stopping.
    keep: usize,
    /// Optional `HAVING` predicate remapped to Stage-1 columns `[0 = fk, 1.. = aggs]`.
    pre_having: Option<TypedExpr>,
    /// `ORDER BY` expressions remapped to Stage-1 columns `[0 = fk, 1.. = aggs]`.
    order_exprs: Vec<(TypedExpr, Order)>,
}

type DimMap = HashMap<SqlSetKey, Vec<Value>>;

impl PreAggJoin {
    /// Attempts to plan functional-dependency or star-schema pre-aggregation pushdown for `s` and
    /// `ap` (single-join or multi-dimension star joins).
    pub(crate) fn plan(
        s: &BoundSelect,
        ap: &AggregatePlan,
        out_types: &[DataType],
    ) -> Option<Self> {
        if !s.ctes.is_empty()
            || !s.unions.is_empty()
            || !s.outer_refs.is_empty()
            || s.joins.is_empty()
            || ap.groups.is_empty()
        {
            return None;
        }
        if !s.joins.iter().all(|j| j.kind == JoinKind::Inner) {
            return None;
        }

        // Collect all FROM / JOIN inputs and their global slot spans.
        let mut inputs: Vec<(&BoundFrom, usize, usize)> = Vec::with_capacity(1 + s.joins.len());
        let first_from = s.from.as_ref()?;
        let mut base = 0usize;
        let first_w = from_width(first_from)?;
        inputs.push((first_from, base, first_w));
        base += first_w;
        for join in &s.joins {
            let w = from_width(&join.right)?;
            inputs.push((&join.right, base, w));
            base += w;
        }
        if base != s.input_scope.entries.len() {
            return None;
        }

        // Collect all ON and WHERE conjuncts (equivalent for INNER JOIN).
        let mut all_conjuncts = Vec::new();
        for join in &s.joins {
            if let Some(on) = &join.on {
                split_and(on, &mut all_conjuncts);
            }
        }
        if let Some(flt) = &s.filter {
            split_and(flt, &mut all_conjuncts);
        }

        // Try each input as the star center (`fact`), preferring slot 0 (`FROM fact JOIN ...`).
        for fact_idx in 0..inputs.len() {
            if let Some(plan) = try_plan_star(s, ap, out_types, &inputs, fact_idx, &all_conjuncts) {
                return Some(plan);
            }
        }
        None
    }

    /// Whether runtime row estimates justify executing via `PreAggJoin` rather than standard
    /// hash join + hash aggregate.
    pub(crate) fn should_use(&self, storage: &dyn Storage) -> bool {
        if self.dims.len() == 1
            && let Some(tn) = &self.top_n
            && tn.keep <= TOPN_LATE_LOOKUP_MAX_KEEP
        {
            return true;
        }
        let mut dim_product: u64 = 1;
        for d in &self.dims {
            let Some(rows) = storage.table_rows_estimate(d.table) else {
                return false;
            };
            if rows == 0 {
                return false;
            }
            dim_product = dim_product.saturating_mul(rows);
        }
        let fact_rows = self
            .fact_table
            .and_then(|t| storage.table_rows_estimate(t))
            .unwrap_or(dim_product);
        if self.dims.len() == 1 && fact_rows <= dim_product {
            return true;
        }
        dim_product <= STAR_SCHEMA_MAX_DIM_ROWS
            && fact_rows >= dim_product.saturating_mul(STAR_SCHEMA_MIN_FANIN)
    }

    /// Pushes `EXPLAIN` lines for this pre-aggregation join (`ADR-0086`).
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let dim_names: Vec<&str> = self.dims.iter().map(|d| d.def.name.as_str()).collect();
        let pk_names: Vec<&str> = self
            .dims
            .iter()
            .map(|d| d.def.columns[d.pk_col.index()].name.as_str())
            .collect();
        let top = match &self.top_n {
            Some(tn) => format!(" top_n={}", tn.keep),
            None => String::new(),
        };
        let reagg = if self.reagg.is_some() { " reagg" } else { "" };
        out.push(format!(
            "PreAggJoin {} on=({}){top}{reagg}",
            dim_names.join(","),
            pk_names.join(",")
        ));
        out.nest(|out| self.fact_agg.explain(env, storage, out))
    }

    /// Numbers parameter scans inside the nested Stage-1 aggregation.
    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        self.fact_agg.number_scans(next);
    }

    /// Executes Stage 1 pre-aggregation and Stage 2 dimension lookup (with optional small/filtered
    /// dimension pre-scan, semi-join PK pushdown, Top-N early stop, or algebraic re-aggregation).
    pub(crate) fn run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        if let Some(tn) = &self.top_n {
            debug_assert_eq!(self.dims.len(), 1);
            return self.run_top_n(tn, env, storage);
        }

        // Pre-scan filtered or small dimensions up front into in-memory PK maps. If any filtered
        // dimension produces zero surviving rows, short-circuit without touching `fact`.
        let mut prescan_held = Reservation::new(env.rc);
        let mut prescanned: Vec<Option<DimMap>> = Vec::with_capacity(self.dims.len());
        let mut best_push: Option<(usize, usize)> = None; // (dim_idx, surviving_count)
        for (idx, dim) in self.dims.iter().enumerate() {
            let est = storage.table_rows_estimate(dim.table);
            let should_prescan = if dim.filter.is_some() {
                est.is_some_and(|n| n <= STAR_SCHEMA_MAX_DIM_ROWS)
            } else {
                self.dims.len() > 1 || est.is_some_and(|n| n <= SMALL_DIM_PRESCAN_ROWS)
            };
            if should_prescan {
                let map = prescan_dim(dim, &env, storage, &mut prescan_held)?;
                if map.is_empty() {
                    return Ok(Box::new(std::iter::empty()));
                }
                if dim.filter.is_some()
                    && self.fact_table.is_some()
                    && map.len() <= SEMI_JOIN_MAX_KEYS
                    && best_push.is_none_or(|(_, best_n)| map.len() < best_n)
                {
                    best_push = Some((idx, map.len()));
                }
                prescanned.push(Some(map));
            } else {
                prescanned.push(None);
            }
        }

        // Push the most selective filtered dimension's surviving PKs into Stage 1 via `fold_keyed`
        // so `fact` can exploit indexes on `fact.fk`.
        let push_keys: Option<(usize, Vec<Value>)> = best_push.map(|(dim_idx, _)| {
            let map = prescanned[dim_idx]
                .as_ref()
                .expect("best_push refers to a prescanned dimension");
            let vals: Vec<Value> = map.values().map(|row| row[0].clone()).collect();
            (self.dims[dim_idx].fact_fk_local, vals)
        });

        if let Some(specs) = &self.reagg {
            return self.run_reagg(specs, &prescanned, prescan_held, push_keys, env, storage);
        }
        let iter = self.fact_agg.fold_keyed(env, storage, push_keys)?;
        Ok(Box::new(StreamingDimLookup {
            plan: self,
            prescanned,
            _prescan_held: prescan_held,
            env,
            storage,
            inner: iter,
        }))
    }

    /// Stage-2 dimension lookup followed by algebraic re-aggregation (including `AVG` from
    /// Stage-1 `(SUM, COUNT)`) when `GROUP BY` omits at least one dimension PK.
    fn run_reagg<'a>(
        &'a self,
        specs: &[Stage2Agg],
        prescanned: &[Option<DimMap>],
        prescan_held: Reservation<'a>,
        push_keys: Option<(usize, Vec<Value>)>,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>> {
        let mut held = Reservation::new(env.rc);
        let metered = env.rc.metered();
        let dcount = self.dims.len();
        let gcount = self.dim_groups.len();
        let mut index: HashMap<Vec<SqlSetKey>, usize> = HashMap::new();
        let mut groups: Vec<(Vec<Value>, Vec<ReaggState>)> = Vec::new();

        for batch in self.fact_agg.fold_keyed(env, storage, push_keys)? {
            env.rc.check_cancel()?;
            let batch = batch?;
            let rows = extract_non_null_fk_rows(&batch, dcount);
            if rows.is_empty() {
                continue;
            }
            let stage1_cols = batch.columns().len();
            let matched = self.match_dim_rows(&rows, prescanned, &env, storage)?;
            if matched.is_empty() {
                continue;
            }
            let _t = profile::timer(Phase::Aggregate);
            for (gvals, row_idx) in matched {
                if gvals.iter().any(|v| matches!(v, Value::Json(_))) {
                    return Err(Error::InvalidQuery {
                        message: "GROUP BY on Json".into(),
                    });
                }
                let set: Vec<SqlSetKey> = gvals.iter().cloned().map(SqlSetKey).collect();
                let gid = match index.get(&set) {
                    Some(&g) => g,
                    None => {
                        if metered {
                            let kb: usize = gvals.iter().map(value_bytes).sum();
                            let bytes = REAGG_GROUP_BYTES + kb * 2 + specs.len() * 64;
                            held.grow(bytes)?;
                        }
                        let states: Vec<ReaggState> = specs.iter().map(ReaggState::new).collect();
                        let g = groups.len();
                        index.insert(set, g);
                        groups.push((gvals, states));
                        g
                    }
                };
                let row = &rows[row_idx];
                debug_assert_eq!(row.len(), stage1_cols);
                for (state, spec) in groups[gid].1.iter_mut().zip(specs) {
                    match (state, spec) {
                        (ReaggState::Std(st), Stage2Agg::Combine { stage1_col, .. }) => {
                            st.push(row[dcount + *stage1_col].clone(), &mut held)?;
                        }
                        (
                            ReaggState::Avg { acc, input },
                            Stage2Agg::Avg {
                                sum_col, count_col, ..
                            },
                        ) => {
                            let cnt = match row[dcount + *count_col] {
                                Value::Int64(n) if n > 0 => n.cast_unsigned(),
                                _ => 0,
                            };
                            acc.push_partial(&row[dcount + *sum_col], cnt, *input)?;
                        }
                        _ => unreachable!("ReaggState matches Stage2Agg variant"),
                    }
                }
            }
        }
        drop(prescan_held);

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

    /// Stage 2 with Top-N early stop (single-dimension, PK-preserving): order compact Stage-1 rows
    /// by `ORDER BY`, probe `dim` via `pk_points` in small batches, and stop once `tn.keep`
    /// matching `dim` rows are collected.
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

        let no_prescan: [Option<DimMap>; 1] = [None];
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
                if let Some(rb) = self.probe_dim_rows(
                    &chunk,
                    stage1_cols,
                    &no_prescan,
                    Some(need),
                    &env,
                    storage,
                )? {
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
                if let Some(rb) = self.probe_dim_rows(
                    &chunk,
                    stage1_cols,
                    &no_prescan,
                    Some(need),
                    &env,
                    storage,
                )? {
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
                if let Some(rb) = self.probe_dim_rows(
                    &chunk,
                    stage1_cols,
                    &no_prescan,
                    Some(need),
                    &env,
                    storage,
                )? {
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

    /// Probes every dimension for `rows` (using pre-scanned in-memory maps when present, or
    /// batched `Storage::pk_points` otherwise) and returns `(evaluated_group_values, row_index)`
    /// for every row matching all dimensions.
    fn match_dim_rows(
        &self,
        rows: &[Vec<Value>],
        prescanned: &[Option<DimMap>],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Vec<(Vec<Value>, usize)>> {
        let dcount = self.dims.len();
        let mut local_maps: Vec<Option<DimMap>> = Vec::with_capacity(dcount);
        for (j, dim) in self.dims.iter().enumerate() {
            if prescanned[j].is_some() {
                local_maps.push(None);
                continue;
            }
            let fks: Vec<Value> = rows.iter().map(|r| r[j].clone()).collect();
            let dim_batch = storage.pk_points(dim.table, &fks, &dim.cols)?;
            if dim_batch.row_ids.is_empty() {
                return Ok(Vec::new());
            }
            let dim_len = dim_batch.row_ids.len();
            let mut map: DimMap = HashMap::with_capacity(dim_len);
            for r in 0..dim_len {
                let mut dim_row = Vec::with_capacity(dim.cols.len());
                for c in &dim_batch.columns {
                    dim_row.push(c.get(r));
                }
                if let Some(flt) = &dim.filter {
                    let v = eval_row(flt, &dim_row, &[], env)?;
                    if !matches!(v, Value::Bool(true)) {
                        continue;
                    }
                }
                map.insert(SqlSetKey(dim_row[0].clone()), dim_row);
            }
            if map.is_empty() {
                return Ok(Vec::new());
            }
            local_maps.push(Some(map));
        }

        let total_dim_cols: usize = self.dims.iter().map(|d| d.cols.len()).sum();
        let mut combined_dim_row: Vec<Value> = Vec::with_capacity(total_dim_cols);
        let mut out = Vec::with_capacity(rows.len());
        'row: for (ri, row) in rows.iter().enumerate() {
            combined_dim_row.clear();
            for j in 0..dcount {
                let map = prescanned[j]
                    .as_ref()
                    .or(local_maps[j].as_ref())
                    .expect("dimension map populated");
                let Some(drow) = map.get(&SqlSetKey(row[j].clone())) else {
                    continue 'row;
                };
                combined_dim_row.extend_from_slice(drow);
            }
            let mut gvals = Vec::with_capacity(self.dim_groups.len());
            for g in &self.dim_groups {
                gvals.push(eval_row(g, &combined_dim_row, &[], env)?);
            }
            out.push((gvals, ri));
        }
        Ok(out)
    }

    /// Probes dimensions for `rows` (where `row[0..dcount]` are the FKs and
    /// `row[dcount..stage1_cols]` are the aggregates) and builds a `ResultBatch` of
    /// `[groups..., aggs...]`, stopping after `max_emit` rows if set.
    fn probe_dim_rows(
        &self,
        rows: &[Vec<Value>],
        stage1_cols: usize,
        prescanned: &[Option<DimMap>],
        max_emit: Option<usize>,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<ResultBatch>> {
        let matched = self.match_dim_rows(rows, prescanned, env, storage)?;
        if matched.is_empty() {
            return Ok(None);
        }
        let dcount = self.dims.len();
        let gcount = self.dim_groups.len();
        let take = max_emit.map_or(matched.len(), |m| m.min(matched.len()));
        let mut out_cols: Vec<Column> = self
            .out_types
            .iter()
            .map(|t| Column::with_capacity(*t, take))
            .collect();
        for (gvals, ri) in matched.into_iter().take(take) {
            let row = &rows[ri];
            for (i, gv) in gvals.iter().enumerate() {
                out_cols[i]
                    .try_push(gv)
                    .map_err(|message| Error::InvalidQuery { message })?;
            }
            for (j, av) in row[dcount..stage1_cols].iter().enumerate() {
                out_cols[gcount + j]
                    .try_push(av)
                    .map_err(|message| Error::InvalidQuery { message })?;
            }
        }
        Ok(Some(ResultBatch::new(out_cols)))
    }

    /// Streaming Stage-2 lookup for one Stage-1 `ResultBatch` (non-Top-N, PK-preserving path).
    fn probe_dim_batch(
        &self,
        batch: &ResultBatch,
        prescanned: &[Option<DimMap>],
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<ResultBatch>> {
        let rows = extract_non_null_fk_rows(batch, self.dims.len());
        if rows.is_empty() {
            return Ok(None);
        }
        let stage1_cols = batch.columns().len();
        self.probe_dim_rows(&rows, stage1_cols, prescanned, None, env, storage)
    }
}

/// Scans a small/filtered dimension table once into an in-memory `HashMap<pk, dim_row>`.
fn prescan_dim(
    dim: &DimJoin,
    env: &Env<'_>,
    storage: &dyn Storage,
    held: &mut Reservation<'_>,
) -> Result<DimMap> {
    let empty_filters = ScanFilters::default();
    let mut map: DimMap = HashMap::new();
    let metered = env.rc.metered();
    for batch in storage.scan(dim.table, &dim.cols, &empty_filters)? {
        env.rc.check_cancel()?;
        let batch = batch?;
        let n = batch.row_ids.len();
        for r in 0..n {
            let mut row = Vec::with_capacity(dim.cols.len());
            for c in &batch.columns {
                row.push(c.get(r));
            }
            if row[0] == Value::Null {
                continue;
            }
            if let Some(flt) = &dim.filter {
                let v = eval_row(flt, &row, &[], env)?;
                if !matches!(v, Value::Bool(true)) {
                    continue;
                }
            }
            if metered {
                let rb: usize = row.iter().map(value_bytes).sum();
                held.grow(REAGG_GROUP_BYTES + rb + value_bytes(&row[0]))?;
            }
            map.insert(SqlSetKey(row[0].clone()), row);
        }
    }
    Ok(map)
}

/// Extracts Stage-1 rows whose `0..dcount` foreign-key columns are all non-NULL.
fn extract_non_null_fk_rows(batch: &ResultBatch, dcount: usize) -> Vec<Vec<Value>> {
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

/// Streaming iterator joining Stage-1 pre-aggregated batches with dimensions.
// mem-bounded: accounted via Meter, MemoryGuard, MemorySlot, or explicit pool/cap
struct StreamingDimLookup<'a> {
    plan: &'a PreAggJoin,
    prescanned: Vec<Option<DimMap>>,
    _prescan_held: Reservation<'a>,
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
            match self
                .plan
                .probe_dim_batch(&batch, &self.prescanned, &self.env, self.storage)
            {
                Ok(Some(out)) => return Some(Ok(out)),
                Ok(None) => {}
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
struct DimCand<'a> {
    table: TableId,
    def: &'a Arc<TableDef>,
    base: usize,
    width: usize,
    pk_col: ColumnId,
    pk_global: usize,
    pk_dt: DataType,
    live: Vec<ColumnId>,
}

#[allow(clippy::too_many_arguments)]
fn try_plan_star(
    s: &BoundSelect,
    ap: &AggregatePlan,
    out_types: &[DataType],
    inputs: &[(&BoundFrom, usize, usize)],
    fact_idx: usize,
    all_conjuncts: &[&TypedExpr],
) -> Option<PreAggJoin> {
    let (fact_from, fact_base, fact_w) = inputs[fact_idx];
    let in_fact = |slot: usize| slot >= fact_base && slot < fact_base + fact_w;

    // Every non-fact input must be a base table with a single-column non-float key PK.
    let mut dim_cands: Vec<DimCand<'_>> = Vec::with_capacity(inputs.len() - 1);
    for (idx, &(from, base, width)) in inputs.iter().enumerate() {
        if idx == fact_idx {
            continue;
        }
        let BoundFrom::Table { table_id, def, .. } = from else {
            return None;
        };
        if def.primary_key.len() != 1 {
            return None;
        }
        let pk_col = def.primary_key[0];
        let live: Vec<ColumnId> = def.live_columns().map(|(id, _)| id).collect();
        let pk_local = live.iter().position(|c| *c == pk_col)?;
        let pk_dt = def.columns[pk_col.index()].data_type;
        if !pk_dt.is_key_type() || matches!(pk_dt, DataType::Float32 | DataType::Float64) {
            return None;
        }
        dim_cands.push(DimCand {
            table: *table_id,
            def,
            base,
            width,
            pk_col,
            pk_global: base + pk_local,
            pk_dt,
            live,
        });
    }
    let dcount = dim_cands.len();
    let dim_of_slot = |slot: usize| -> Option<usize> {
        dim_cands
            .iter()
            .position(|d| slot >= d.base && slot < d.base + d.width)
    };

    // Partition conjuncts into star equi-joins (`dim_j.pk = fact.fk_j`), fact-only, and dim_j-only.
    let mut dim_fk_globals: Vec<Option<usize>> = vec![None; dcount];
    let mut fact_preds: Vec<TypedExpr> = Vec::new();
    let mut dim_preds: Vec<Vec<TypedExpr>> = vec![Vec::new(); dcount];
    for &c in all_conjuncts {
        if has_subquery_or_volatile_or_fts(c) {
            return None;
        }
        let mut refs = Vec::new();
        collect_depth0_slots(c, &mut refs);
        let touches_fact = refs.iter().any(|&x| in_fact(x));
        let mut touched_dim: Option<usize> = None;
        for &r in &refs {
            if let Some(di) = dim_of_slot(r) {
                match touched_dim {
                    None => touched_dim = Some(di),
                    Some(prev) if prev == di => {}
                    Some(_) => return None, // dim-to-dim predicate
                }
            }
        }
        match (touches_fact, touched_dim) {
            (true, Some(di)) => {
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
                let fk = if lhs_s == dim_cands[di].pk_global && in_fact(rhs_s) {
                    rhs_s
                } else if rhs_s == dim_cands[di].pk_global && in_fact(lhs_s) {
                    lhs_s
                } else {
                    return None;
                };
                match dim_fk_globals[di] {
                    None => dim_fk_globals[di] = Some(fk),
                    Some(prev) if prev == fk => {}
                    Some(_) => return None,
                }
            }
            (false, Some(di)) => dim_preds[di].push(c.clone()),
            (_, None) => fact_preds.push(c.clone()),
        }
    }

    let mut fact_fk_globals: Vec<usize> = Vec::with_capacity(dcount);
    let mut fact_fk_locals: Vec<usize> = Vec::with_capacity(dcount);
    for (di, fk_opt) in dim_fk_globals.into_iter().enumerate() {
        let fk_global = fk_opt?;
        let fk_dt = s.input_scope.entries.get(fk_global)?.binding.data_type;
        if fk_dt != dim_cands[di].pk_dt {
            return None;
        }
        fact_fk_globals.push(fk_global);
        fact_fk_locals.push(fk_global - fact_base);
    }

    // Check GROUP BY: every group expr must depend only on dim slots (or `fact.fk_j`).
    let mut pk_group_positions: Vec<Vec<usize>> = vec![Vec::new(); dcount];
    for (gi, g) in ap.groups.iter().enumerate() {
        if has_subquery_or_volatile_or_fts(g) {
            return None;
        }
        if let TypedExpr::Column(b) = g
            && b.depth == 0
        {
            for di in 0..dcount {
                if b.slot.0 == dim_cands[di].pk_global || b.slot.0 == fact_fk_globals[di] {
                    pk_group_positions[di].push(gi);
                }
            }
        }
        let mut refs = Vec::new();
        collect_depth0_slots(g, &mut refs);
        if !refs
            .iter()
            .all(|&x| dim_of_slot(x).is_some() || fact_fk_globals.contains(&x))
        {
            return None;
        }
    }
    let all_pks_covered = pk_group_positions.iter().all(|v| !v.is_empty());

    // Check aggregates: every expression in every aggregate must reference only `fact` slots.
    for agg in &ap.aggs {
        if !agg_refs_only_fact(agg, &in_fact) {
            return None;
        }
    }

    // Build Stage-1 aggregates and optional Stage-2 algebraic combiners (including AVG -> (SUM, COUNT)).
    let (stage1_aggs, stage1_widen, reagg) = if all_pks_covered {
        let remapped: Vec<PlanAgg> = ap.aggs.iter().map(|a| remap_agg(a, fact_base)).collect();
        (remapped, Vec::new(), None)
    } else {
        let mut s1: Vec<PlanAgg> = Vec::with_capacity(ap.aggs.len());
        let mut s1_widen: Vec<bool> = Vec::with_capacity(ap.aggs.len());
        let mut s2: Vec<Stage2Agg> = Vec::with_capacity(ap.aggs.len());
        for agg in &ap.aggs {
            match agg {
                PlanAgg::Std(AggFunc::Avg, Some(arg), flt, obs) if obs.is_empty() => {
                    let input_type = arg.data_type();
                    let shifted_arg = shift_slots(arg.clone(), fact_base);
                    let shifted_flt = flt.clone().map(|e| shift_slots(e, fact_base));
                    // Accumulate integer inputs natively in `i128` (`Aggregator` / `AggState`)
                    // and widen only at per-group finalization to `Decimal(38, 0)`, avoiding
                    // per-row casting while preventing premature `i64` overflow.
                    let widen_sum = input_type.is_some_and(DataType::is_integer);
                    let sum_col = s1.len();
                    s1.push(PlanAgg::Std(
                        AggFunc::Sum,
                        Some(shifted_arg.clone()),
                        shifted_flt.clone(),
                        Vec::new(),
                    ));
                    s1_widen.push(widen_sum);
                    let count_col = s1.len();
                    s1.push(PlanAgg::Std(
                        AggFunc::Count,
                        Some(shifted_arg),
                        shifted_flt,
                        Vec::new(),
                    ));
                    s1_widen.push(false);
                    s2.push(Stage2Agg::Avg {
                        sum_col,
                        count_col,
                        input_type,
                    });
                }
                other => {
                    let combiner = stage2_combiner(other)?;
                    let stage1_col = s1.len();
                    s1.push(remap_agg(other, fact_base));
                    s1_widen.push(false);
                    s2.push(Stage2Agg::Combine {
                        func: combiner,
                        stage1_col,
                    });
                }
            }
        }
        (s1, s1_widen, Some(s2))
    };

    // Collect needed columns per dimension (always placing `pk_col` at local slot 0).
    let mut dim_cols: Vec<Vec<ColumnId>> = dim_cands.iter().map(|d| vec![d.pk_col]).collect();
    let register_dim_col = |cols: &mut Vec<ColumnId>, col: ColumnId| -> usize {
        cols.iter().position(|c| *c == col).unwrap_or_else(|| {
            cols.push(col);
            cols.len() - 1
        })
    };

    // Pass 1: register columns referenced by each dimension's filter and by `ap.groups`.
    let mut dim_filters: Vec<Option<TypedExpr>> = Vec::with_capacity(dcount);
    for (di, preds) in dim_preds.into_iter().enumerate() {
        if preds.is_empty() {
            dim_filters.push(None);
            continue;
        }
        let mut mapped = Vec::with_capacity(preds.len());
        for mut p in preds {
            let mut ok = true;
            remap_single_dim_in_place(
                &mut p,
                dim_cands[di].base,
                fact_fk_globals[di],
                &dim_cands[di].live,
                &mut |col| register_dim_col(&mut dim_cols[di], col),
                &mut ok,
            );
            if !ok {
                return None;
            }
            mapped.push(p);
        }
        dim_filters.push(combine_and(mapped));
    }

    // Register any additional dimension columns referenced in `ap.groups`.
    for g in &ap.groups {
        let mut refs = Vec::new();
        collect_depth0_slots(g, &mut refs);
        for slot in refs {
            if let Some(di) = dim_of_slot(slot) {
                let local = slot - dim_cands[di].base;
                let col = *dim_cands[di].live.get(local)?;
                register_dim_col(&mut dim_cols[di], col);
            }
        }
    }

    // Compute per-dimension offsets in the concatenated `[dim_0.cols..., dim_1.cols..., ...]` tuple.
    let mut dim_offsets: Vec<usize> = Vec::with_capacity(dcount);
    let mut off = 0usize;
    for cols in &dim_cols {
        dim_offsets.push(off);
        off += cols.len();
    }

    // Pass 2: remap `ap.groups` into the concatenated dimension tuple.
    let mut dim_groups: Vec<TypedExpr> = Vec::with_capacity(ap.groups.len());
    for g in &ap.groups {
        let mut out = g.clone();
        let mut ok = true;
        remap_star_group_in_place(
            &mut out,
            &dim_cands,
            &fact_fk_globals,
            &dim_cols,
            &dim_offsets,
            &mut ok,
        );
        if !ok {
            return None;
        }
        dim_groups.push(out);
    }

    // Build Stage-1 `BoundSelect` over `fact` alone.
    let mut fact_filter_preds: Vec<TypedExpr> = fact_preds
        .into_iter()
        .map(|p| shift_slots(p, fact_base))
        .collect();
    let mut fact_fk_exprs: Vec<TypedExpr> = Vec::with_capacity(dcount);
    let mut non_null_added: Vec<usize> = Vec::new();
    for di in 0..dcount {
        let fk_local = fact_fk_locals[di];
        let fk_dt = dim_cands[di].pk_dt;
        let fk_expr = TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(fk_local),
            depth: 0,
            data_type: fk_dt,
        });
        let fk_nullable = match fact_from {
            BoundFrom::Table { def, .. } => def
                .live_columns()
                .nth(fk_local)
                .is_none_or(|(_, c)| c.nullable),
            _ => true,
        };
        if fk_nullable && !non_null_added.contains(&fk_local) {
            non_null_added.push(fk_local);
            fact_filter_preds.push(TypedExpr::Not(Box::new(TypedExpr::IsNull(Box::new(
                fk_expr.clone(),
            )))));
        }
        fact_fk_exprs.push(fk_expr);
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
    let fact_agg = aggregate::plan_from_parts_with_widened(
        &fact_select,
        fact_fk_exprs,
        stage1_aggs,
        &stage1_widen,
    )?;
    let fact_table = match fact_from {
        BoundFrom::Table { table_id, .. } => Some(*table_id),
        _ => None,
    };

    let dims: Vec<DimJoin> = dim_cands
        .into_iter()
        .zip(fact_fk_locals)
        .zip(dim_cols)
        .zip(dim_filters)
        .map(|(((cand, fact_fk_local), cols), filter)| DimJoin {
            table: cand.table,
            def: Arc::clone(cand.def),
            pk_col: cand.pk_col,
            fact_fk_local,
            cols,
            filter,
        })
        .collect();

    // Check optional Top-N early stop (single-dimension, PK-preserving, constant LIMIT).
    let top_n = if dims.len() == 1 && reagg.is_none() {
        plan_top_n(s, ap, &pk_group_positions[0])
    } else {
        None
    };

    Some(PreAggJoin {
        fact_agg,
        fact_table,
        dims,
        dim_groups,
        out_types: out_types.to_vec(),
        top_n,
        reagg,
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

fn remap_single_dim_in_place(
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
        remap_single_dim_in_place(c, dim_base, fact_fk_global, dim_live, dim_col_pos, ok);
    });
}

fn remap_star_group_in_place(
    e: &mut TypedExpr,
    dim_cands: &[DimCand<'_>],
    fact_fk_globals: &[usize],
    dim_cols: &[Vec<ColumnId>],
    dim_offsets: &[usize],
    ok: &mut bool,
) {
    if let TypedExpr::Column(b) = e
        && b.depth == 0
    {
        let s = b.slot.0;
        if let Some(di) = fact_fk_globals.iter().position(|&fk| fk == s) {
            b.slot = SlotId(dim_offsets[di]);
        } else if let Some(di) = dim_cands
            .iter()
            .position(|d| s >= d.base && s < d.base + d.width)
            && let Some(&col) = dim_cands[di].live.get(s - dim_cands[di].base)
            && let Some(pos) = dim_cols[di].iter().position(|&c| c == col)
        {
            b.slot = SlotId(dim_offsets[di] + pos);
        } else {
            *ok = false;
        }
    }
    e.for_each_child_mut(|c| {
        remap_star_group_in_place(c, dim_cands, fact_fk_globals, dim_cols, dim_offsets, ok);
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
