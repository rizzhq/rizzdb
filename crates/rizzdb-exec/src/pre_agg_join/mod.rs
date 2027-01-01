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

mod plan;
mod stage2;

use self::plan::{from_width, split_and, try_plan_star};
use self::stage2::{
    StreamingDimLookup, TopNStage2Iter, TopNStage2Source, estimate_batch_bytes,
    extract_non_null_fk_rows, prescan_dim, push_non_null_fk_batch, stream_reagg_groups,
};
use rizzdb_core::FoldMap;
use std::sync::Arc;

use rizzdb_core::ast::{AggFunc, Order};
use rizzdb_core::ctx::Reservation;
use rizzdb_core::profile::{self, Phase};
use rizzdb_core::query_memory::{columns_bytes, value_bytes};
use rizzdb_core::{
    AvgAcc, Column, ColumnId, DataType, Error, Result, ResultBatch, SqlSetKey, TableDef, TableId,
    Value,
};
use rizzdb_sql::{AggregatePlan, BoundFrom, BoundSelect, JoinKind, TypedExpr};

use crate::agg::{AggState, SoftCharge};
use crate::aggregate::Aggregate;
use crate::expr::{Env, eval_row};
use crate::select::OUT_BATCH_ROWS;
use crate::spill::RunSorter;
use crate::storage::Storage;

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
pub(super) struct DimJoin {
    pub(super) table: TableId,
    pub(super) def: Arc<TableDef>,
    pub(super) pk_col: ColumnId,
    /// Slot index of `fact`'s foreign key column (in `fact`'s local live-column space).
    pub(super) fact_fk_local: usize,
    /// Columns fetched from `dim`; `cols[0]` is always `pk_col`.
    pub(super) cols: Vec<ColumnId>,
    /// Residual `WHERE` predicate over this dimension alone (slots remapped to `0..cols.len()`).
    pub(super) filter: Option<TypedExpr>,
}

/// Stage-2 algebraic re-aggregation specification for one output aggregate column.
#[derive(Clone, Debug)]
pub(super) enum Stage2Agg {
    /// Standard algebraic combiner reading Stage-1 aggregate offset `stage1_col` (after the `d`
    /// foreign-key columns).
    Combine { func: AggFunc, stage1_col: usize },
    /// Integer or narrow-decimal `SUM(expr)` widened to `Decimal(38, s)` in Stage 1 to avoid
    /// premature per-FK narrow overflow, combined in exact 192-bit arithmetic and narrowed back
    /// to `target` (`Int64` or `Decimal(18, s)`) at Stage-2 finalization.
    SumWidened { stage1_col: usize, target: DataType },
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
    SumWidened {
        sums: crate::kernels::Sums,
        target: DataType,
    },
    Avg {
        acc: AvgAcc,
        input: Option<DataType>,
    },
}

impl ReaggState {
    fn new(spec: &Stage2Agg, seed: (u64, u64)) -> Self {
        match spec {
            Stage2Agg::Combine { func, .. } => Self::Std(AggState::new_with_seed(*func, seed)),
            Stage2Agg::SumWidened { target, .. } => Self::SumWidened {
                sums: crate::kernels::Sums::default(),
                target: *target,
            },
            Stage2Agg::Avg { input_type, .. } => Self::Avg {
                acc: AvgAcc::default(),
                input: *input_type,
            },
        }
    }

    fn finish(self, mem: &mut dyn crate::agg::Charge) -> Result<Value> {
        match self {
            Self::Std(s) => s.finish(mem),
            Self::SumWidened { sums, target } => {
                if sums.non_null == 0 {
                    Ok(Value::Null)
                } else {
                    let exact = sums.exact_i128().ok_or(Error::NumericOverflow)?;
                    target.sum_finish(exact)
                }
            }
            Self::Avg { acc, input } => acc.finish(input),
        }
    }
}

/// Planned pre-aggregation pushdown with late dimension lookup.
#[derive(Clone, Debug)]
pub(crate) struct PreAggJoin {
    /// Stage 1: aggregation over `fact` grouped by `[fk_0, ..., fk_{d-1}]`, outputting
    /// `[fk_0, ..., fk_{d-1}, stage1_agg_0, ...]`.
    pub(crate) fact_agg: Aggregate,
    /// Optional base table ID of `fact`, for runtime row-estimate cost check and semi-join pushdown.
    pub(super) fact_table: Option<TableId>,
    /// One or more dimension tables joined to `fact` via `dim_j.pk = fact.fk_j`.
    pub(super) dims: Vec<DimJoin>,
    /// Group output expressions evaluated over the concatenated dimension tuple
    /// `[dim_0.cols..., dim_1.cols..., ...]`.
    pub(super) dim_groups: Vec<TypedExpr>,
    /// Output column types `[groups..., aggs...]`, matching the enclosing [`Aggregate`].
    pub(super) out_types: Vec<DataType>,
    /// Optional Top-N early-stop plan (single-dim, PK-preserving, constant `LIMIT`).
    pub(super) top_n: Option<TopNPlan>,
    /// Stage-2 algebraic combiners when `GROUP BY` omits at least one `dim_j.pk` / `fact.fk_j`.
    pub(super) reagg: Option<Vec<Stage2Agg>>,
    /// For PK-preserving plans (`reagg.is_none()`), target output type for Stage-1 integer or
    /// narrow-decimal `SUM` columns that were widened to `Decimal(38, s)` in Stage 1 and must be
    /// narrowed back after dimension matching drops unmatched `fact` groups.
    pub(super) narrow_sums: Vec<Option<DataType>>,
}

/// Stage-2 Top-N early-stop metadata over Stage-1 `[fk, agg_0, ..., agg_{m-1}]` columns.
#[derive(Clone, Debug)]
pub(super) struct TopNPlan {
    /// `offset + limit` verified `dim` matches needed before stopping.
    pub(super) keep: usize,
    /// Optional `HAVING` predicate remapped to Stage-1 columns `[0 = fk, 1.. = aggs]`.
    pub(super) pre_having: Option<TypedExpr>,
    /// `ORDER BY` expressions remapped to Stage-1 columns `[0 = fk, 1.. = aggs]`.
    pub(super) order_exprs: Vec<(TypedExpr, Order)>,
}

type DimMap = FoldMap<SqlSetKey, Vec<Value>>;

/// Computes the total Top-N candidate retention count `offset + limit` without overflow.
#[inline]
pub(crate) fn top_n_keep_bound(offset: Option<usize>, limit: usize) -> usize {
    offset.unwrap_or(0).saturating_add(limit)
}

/// Evaluates whether a star-schema join's dimension product and fact row estimate satisfy
/// `PreAggJoin` cost bounds without overflowing on arbitrary `u64` cardinalities.
#[inline]
pub(crate) fn star_dim_product_and_cost(
    dim_rows: &[u64],
    fact_rows: Option<u64>,
) -> Option<(u64, bool)> {
    let mut dim_product: u64 = 1;
    for &rows in dim_rows {
        if rows == 0 {
            return None;
        }
        dim_product = dim_product.saturating_mul(rows);
    }
    let fact = fact_rows.unwrap_or(dim_product);
    let cost_ok = (dim_rows.len() == 1 && fact <= dim_product)
        || (dim_product <= STAR_SCHEMA_MAX_DIM_ROWS
            && fact >= dim_product.saturating_mul(STAR_SCHEMA_MIN_FANIN));
    Some((dim_product, cost_ok))
}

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
        if !s.joins.iter().all(|j| {
            // scope: planner bail-out, not a scoping rule (star pre-agg reads explicit ON only).
            j.kind == JoinKind::Inner && !j.natural && j.using.is_empty()
        }) {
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

    /// Whether runtime row estimates and available memory headroom justify executing via
    /// `PreAggJoin` rather than standard (spillable) Grace hash join + hash aggregate.
    pub(crate) fn should_use(&self, storage: &dyn Storage, env: &Env<'_>) -> bool {
        if self.dims.len() == 1
            && let Some(tn) = &self.top_n
            && tn.keep <= TOPN_LATE_LOOKUP_MAX_KEEP
        {
            return true;
        }
        let mut dim_rows = Vec::with_capacity(self.dims.len());
        let mut prescan_est: usize = 0;
        for d in &self.dims {
            let Some(rows) = storage.table_rows_estimate(d.table) else {
                return false;
            };
            if rows == 0 {
                return false;
            }
            dim_rows.push(rows);
            let will_prescan = if d.filter.is_some() {
                rows <= STAR_SCHEMA_MAX_DIM_ROWS
            } else {
                self.dims.len() > 1 || rows <= SMALL_DIM_PRESCAN_ROWS
            };
            if will_prescan {
                let per_row = REAGG_GROUP_BYTES.saturating_add(d.cols.len().saturating_mul(48));
                prescan_est = prescan_est.saturating_add(
                    usize::try_from(rows)
                        .unwrap_or(usize::MAX)
                        .saturating_mul(per_row),
                );
            }
        }
        let fact_rows = self.fact_table.and_then(|t| storage.table_rows_estimate(t));
        let Some((dim_product, cost_ok)) = star_dim_product_and_cost(&dim_rows, fact_rows) else {
            return false;
        };
        if !cost_ok {
            return false;
        }
        if !env.rc.metered() {
            return true;
        }
        let mut est_bytes = prescan_est;
        if let Some(specs) = &self.reagg {
            let per_group = REAGG_GROUP_BYTES
                .saturating_add(self.dim_groups.len().saturating_mul(48))
                .saturating_add(specs.len().saturating_mul(64));
            est_bytes = est_bytes.saturating_add(
                usize::try_from(dim_product)
                    .unwrap_or(usize::MAX)
                    .saturating_mul(per_group),
            );
        }
        let needed = est_bytes.saturating_add(env.rc.scan_batch_headroom().max(32 * 1024));
        if env.rc.remaining_bytes().is_some_and(|rem| needed > rem / 2) {
            return false;
        }
        let mut probe = Reservation::new(env.rc);
        probe.try_grow(needed).unwrap_or(false)
    }

    /// Pushes `EXPLAIN` lines for this pre-aggregation join (`docs/internals/query-execution.md`).
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let dim_names: Vec<String> = self.dims.iter().map(|d| d.def.name.display_sql()).collect();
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
    ///
    /// Returns `Ok(None)` if an unspillable in-memory structure (`prescan_dim` or Stage-2 `reagg`)
    /// exceeds the query memory budget and spill storage is available, allowing the caller to fall
    /// back to Grace hash join + spilled `HashAggregate` before any rows are emitted.
    pub(crate) fn try_run<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>> {
        let can_spill = storage.create_spill_file().is_some();
        // Single speculative fallback boundary: before any row is emitted, hold a
        // `SpeculativeGuard` so any `MemoryBudgetExceeded` across `run_top_n`, `prescan_dim`,
        // Stage-1 `fold_keyed` (including storage `ReadBudget` charges), `match_dim_rows`, or
        // Stage-2 `run_reagg` drops all local reservations without latching
        // `Statement::account.exceeded` and returns `Ok(None)` so the caller falls back to Grace
        // hash join + spilled `HashAggregate`.
        let _spec = can_spill.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
        if let Some(tn) = &self.top_n {
            debug_assert_eq!(self.dims.len(), 1);
            match self.run_top_n(tn, env.clone(), storage) {
                Ok(Some(iter)) => return Ok(Some(iter)),
                Ok(None) => {}
                Err(Error::MemoryBudgetExceeded { .. }) if can_spill => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        match self.try_run_speculative(env, storage, can_spill) {
            Ok(iter) => Ok(iter),
            Err(Error::MemoryBudgetExceeded { .. }) if can_spill => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn try_run_speculative<'a>(
        &'a self,
        env: Env<'a>,
        storage: &'a dyn Storage,
        can_spill: bool,
    ) -> Result<Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>> {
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
                let Some(map) = prescan_dim(dim, &env, storage, &mut prescan_held, can_spill)?
                else {
                    return Ok(None);
                };
                if map.is_empty() {
                    return Ok(Some(Box::new(std::iter::empty())));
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
            return self.run_reagg(
                specs,
                &prescanned,
                prescan_held,
                push_keys,
                can_spill,
                env,
                storage,
            );
        }
        let iter = self.fact_agg.fold_keyed(env.clone(), storage, push_keys)?;
        let mut lookup =
            StreamingDimLookup::new(self, prescanned, prescan_held, env, storage, iter);
        lookup.prime_first_batch()?;
        Ok(Some(Box::new(lookup)))
    }

    /// Stage-2 dimension lookup followed by algebraic re-aggregation (including `AVG` from
    /// Stage-1 `(SUM, COUNT)`) when `GROUP BY` omits at least one dimension PK.
    #[allow(clippy::too_many_arguments)]
    fn run_reagg<'a>(
        &'a self,
        specs: &[Stage2Agg],
        prescanned: &[Option<DimMap>],
        prescan_held: Reservation<'a>,
        push_keys: Option<(usize, Vec<Value>)>,
        can_spill: bool,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>> {
        let mut held = Reservation::new(env.rc);
        let metered = env.rc.metered();
        let dcount = self.dims.len();
        let gcount = self.dim_groups.len();
        let seed = env.rc.hash_seed();
        let mut index: FoldMap<Vec<SqlSetKey>, usize> = FoldMap::with_seed(seed);
        let mut groups: Vec<(Vec<Value>, Vec<ReaggState>)> = Vec::new();
        let soft_rc = crate::ctx::SoftResources(env.rc);
        let match_env = if can_spill {
            Env {
                rc: &soft_rc,
                ..env.clone()
            }
        } else {
            env.clone()
        };

        let mut max_batch_bytes = 0usize;
        let mut observed_dim_row_bytes = 0usize;
        let stage1_iter = self.fact_agg.fold_keyed(env.clone(), storage, push_keys)?;
        for batch in stage1_iter {
            env.rc.check_cancel()?;
            let batch = batch?;
            max_batch_bytes = max_batch_bytes.max(columns_bytes(batch.columns(), batch.len()));
            let rows = extract_non_null_fk_rows(&batch, dcount);
            if rows.is_empty() {
                continue;
            }
            let stage1_cols = batch.columns().len();
            let matched = self.match_dim_rows(
                &rows,
                prescanned,
                &mut observed_dim_row_bytes,
                &match_env,
                storage,
            )?;
            if matched.is_empty() {
                continue;
            }
            let _t = profile::timer(Phase::Aggregate);
            for (gvals, row_idx) in matched {
                if gvals.iter().any(|v| matches!(v, Value::Json(_))) {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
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
                            if can_spill {
                                if !held.try_grow(bytes)? {
                                    return Ok(None);
                                }
                            } else {
                                held.grow(bytes)?;
                            }
                        }
                        let states: Vec<ReaggState> =
                            specs.iter().map(|s| ReaggState::new(s, seed)).collect();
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
                            if can_spill {
                                let mut soft = SoftCharge {
                                    held: &mut held,
                                    hit: false,
                                };
                                if let Err(e) =
                                    st.push(row[dcount + *stage1_col].clone(), &mut soft)
                                {
                                    if soft.hit {
                                        return Ok(None);
                                    }
                                    return Err(e);
                                }
                            } else {
                                st.push(row[dcount + *stage1_col].clone(), &mut held)?;
                            }
                        }
                        (
                            ReaggState::SumWidened { sums, target },
                            Stage2Agg::SumWidened { stage1_col, .. },
                        ) => {
                            let val = &row[dcount + *stage1_col];
                            if *val != Value::Null {
                                let exact = target.widened_sum_units(val).ok_or_else(|| {
                                    Error::InvalidQuery {
                                        kind: rizzdb_core::QueryErrorKind::Syntax,
                                        message: "unexpected value in widened SUM re-aggregation"
                                            .into(),
                                    }
                                })?;
                                sums.non_null += 1;
                                sums.add_i128_only(exact);
                            }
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
            if can_spill
                && env.rc.remaining_bytes().is_some_and(|rem| {
                    rem < max_batch_bytes
                        .max(env.rc.scan_batch_headroom())
                        .max(32 * 1024)
                        .saturating_add(8192)
                })
            {
                return Ok(None);
            }
        }
        drop(prescan_held);

        if groups.is_empty() {
            return Ok(Some(Box::new(std::iter::empty())));
        }
        Ok(Some(stream_reagg_groups(
            &self.out_types,
            gcount,
            env.rc,
            groups,
            held,
        )))
    }

    /// Stage 2 with Top-N early stop (single-dimension, PK-preserving): order compact Stage-1 rows
    /// by `ORDER BY`, probe `dim` via `pk_points` in small batches, and stop once `tn.keep`
    /// matching `dim` rows are collected.
    ///
    /// Returns `Ok(None)` if any Stage-1 group overflows a widened `SUM` narrow output type so the
    /// caller falls back to full Stage-2 dimension join (dropping unmatched groups before narrowing
    /// and surfacing `NumericOverflow` on matched groups even when beyond `LIMIT`/`HAVING`).
    fn run_top_n<'a>(
        &'a self,
        tn: &TopNPlan,
        env: Env<'a>,
        storage: &'a dyn Storage,
    ) -> Result<Option<Box<dyn Iterator<Item = Result<ResultBatch>> + 'a>>> {
        let has_widened = self.narrow_sums.iter().any(Option::is_some);
        if tn.keep == 0 {
            if has_widened {
                return Ok(None);
            }
            return Ok(Some(Box::new(std::iter::empty())));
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

        for batch in self.fact_agg.fold(env.clone(), storage)? {
            env.rc.check_cancel()?;
            let batch = batch?;
            let len = batch.len();
            if len == 0 {
                continue;
            }
            let _t = profile::timer(Phase::Aggregate);
            if has_widened {
                let fk_col = &batch.columns()[0];
                for (j, target) in self.narrow_sums.iter().enumerate() {
                    let Some(target) = *target else {
                        continue;
                    };
                    let agg_col = &batch.columns()[1 + j];
                    for r in 0..len {
                        if fk_col.get(r) != Value::Null
                            && target.finish_sum_value(agg_col.get(r)).is_err()
                        {
                            return Ok(None);
                        }
                    }
                }
            }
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
                        col.try_push(&kv).map_err(|e| Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: e.to_string(),
                        })?;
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
                let b = if env.rc.metered() {
                    estimate_batch_bytes(&prepared)
                } else {
                    0
                };
                s.ensure_headroom(crate::spill::sort_upstream_headroom(b, env.rc))?;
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
                s.ensure_headroom(crate::spill::sort_upstream_headroom(batch_bytes, env.rc))?;
                sorter = Some(s);
            }
        }

        if let Some(s) = sorter {
            let sorted = s.finish()?;
            let iter = TopNStage2Iter::new(
                self,
                stage1_cols,
                tn.keep,
                env,
                storage,
                TopNStage2Source::Spilled(sorted),
            )?;
            return Ok(Some(Box::new(iter)));
        }

        // Fast in-memory columnar partial-selection path (zero per-row `Vec<Value>` allocations
        // and O(N) selection instead of O(N log N) full sort), streamed lazily one Stage-2 batch
        // at a time.
        if buffered.is_empty() {
            return Ok(Some(Box::new(std::iter::empty())));
        }
        let topn_headroom = env.rc.scan_batch_headroom().saturating_add(8192);
        if buffered.len() == 1 {
            let batch = buffered.pop().expect("len == 1");
            let idx_bytes = batch.len().saturating_mul(std::mem::size_of::<u32>());
            if env.rc.metered()
                && (!buffered_held.try_grow(idx_bytes)?
                    || env
                        .rc
                        .remaining_bytes()
                        .is_some_and(|rem| rem < topn_headroom))
            {
                drop(buffered_held);
                let mut s = RunSorter::new(sort_specs, env.rc, storage);
                push_non_null_fk_batch(&mut s, &batch)?;
                let iter = TopNStage2Iter::new(
                    self,
                    stage1_cols,
                    tn.keep,
                    env,
                    storage,
                    TopNStage2Source::Spilled(s.finish()?),
                )?;
                return Ok(Some(Box::new(iter)));
            }
            let fk_valid = batch.columns()[0].validity();
            let indices: Vec<u32> = if fk_valid.iter().all(|&v| v) {
                (0..batch.len() as u32).collect()
            } else {
                fk_valid
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &v)| v.then_some(i as u32))
                    .collect()
            };
            let iter = TopNStage2Iter::new(
                self,
                stage1_cols,
                tn.keep,
                env,
                storage,
                TopNStage2Source::SingleBatch {
                    batch,
                    _held: buffered_held,
                    indices,
                    start: 0,
                    sort_specs,
                },
            )?;
            return Ok(Some(Box::new(iter)));
        }
        let total: usize = buffered.iter().map(ResultBatch::len).sum();
        let idx_bytes = total.saturating_mul(std::mem::size_of::<(u32, u32)>());
        if env.rc.metered()
            && (!buffered_held.try_grow(idx_bytes)?
                || env
                    .rc
                    .remaining_bytes()
                    .is_some_and(|rem| rem < topn_headroom))
        {
            drop(buffered_held);
            let mut s = RunSorter::new(sort_specs, env.rc, storage);
            for b in buffered {
                push_non_null_fk_batch(&mut s, &b)?;
            }
            let iter = TopNStage2Iter::new(
                self,
                stage1_cols,
                tn.keep,
                env,
                storage,
                TopNStage2Source::Spilled(s.finish()?),
            )?;
            return Ok(Some(Box::new(iter)));
        }
        let mut indices: Vec<(u32, u32)> = Vec::with_capacity(total.min(1 << 16));
        for (bi, b) in buffered.iter().enumerate() {
            for (ri, &v) in b.columns()[0].validity().iter().enumerate() {
                if v {
                    indices.push((bi as u32, ri as u32));
                }
            }
        }
        let iter = TopNStage2Iter::new(
            self,
            stage1_cols,
            tn.keep,
            env,
            storage,
            TopNStage2Source::MultiBatch {
                buffered,
                _held: buffered_held,
                indices,
                start: 0,
                sort_specs,
            },
        )?;
        Ok(Some(Box::new(iter)))
    }

    /// Probes every dimension for `rows` (using pre-scanned in-memory maps when present, or
    /// batched `Storage::pk_points` otherwise) and returns `(evaluated_group_values, row_index)`
    /// for every row matching all dimensions.
    fn match_dim_rows<R: AsRef<[Value]>>(
        &self,
        rows: &[R],
        prescanned: &[Option<DimMap>],
        observed_dim_row_bytes: &mut usize,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Vec<(Vec<Value>, usize)>> {
        let dcount = self.dims.len();
        let mut held = Reservation::new(env.rc);
        let mut local_maps: Vec<Option<DimMap>> = Vec::with_capacity(dcount);
        for (j, dim) in self.dims.iter().enumerate() {
            if prescanned[j].is_some() {
                local_maps.push(None);
                continue;
            }
            env.rc.check_cancel()?;
            let fks: Vec<Value> = rows.iter().map(|r| r.as_ref()[j].clone()).collect();
            let dim_batch = storage.pk_points(dim.table, &fks, &dim.cols)?;
            if dim_batch.row_ids.is_empty() {
                return Ok(Vec::new());
            }
            let dim_len = dim_batch.row_ids.len();
            let raw_dim_bytes = columns_bytes(&dim_batch.columns, dim_len);
            let avg_dim_row = raw_dim_bytes / dim_len.max(1);
            *observed_dim_row_bytes = (*observed_dim_row_bytes).max(avg_dim_row);
            let dim_batch_bytes = if env.rc.metered() {
                held.grow(raw_dim_bytes)?;
                raw_dim_bytes
            } else {
                0
            };
            let mut map: DimMap =
                FoldMap::with_capacity_and_seed(dim_len.min(OUT_BATCH_ROWS), env.rc.hash_seed());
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
                if env.rc.metered() {
                    let row_b: usize = dim_row
                        .iter()
                        .map(value_bytes)
                        .fold(REAGG_GROUP_BYTES, usize::saturating_add);
                    held.grow(row_b)?;
                }
                map.insert(SqlSetKey(dim_row[0].clone()), dim_row);
            }
            drop(dim_batch);
            if dim_batch_bytes > 0 {
                held.shrink(dim_batch_bytes);
            }
            if map.is_empty() {
                return Ok(Vec::new());
            }
            local_maps.push(Some(map));
        }

        let total_dim_cols: usize = self.dims.iter().map(|d| d.cols.len()).sum();
        let mut combined_dim_row: Vec<Value> = Vec::with_capacity(total_dim_cols.min(4096));
        let mut out = Vec::with_capacity(rows.len().min(OUT_BATCH_ROWS));
        'row: for (ri, row) in rows.iter().enumerate() {
            let row = row.as_ref();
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
            if env.rc.metered() {
                let gv_b: usize = gvals
                    .iter()
                    .map(value_bytes)
                    .fold(32usize, usize::saturating_add);
                held.grow(gv_b)?;
            }
            out.push((gvals, ri));
        }
        Ok(out)
    }

    /// Probes dimensions for `rows` (where `row[0..dcount]` are the FKs and
    /// `row[dcount..stage1_cols]` are the aggregates) and builds a `ResultBatch` of
    /// `[groups..., aggs...]`, stopping after `max_emit` rows if set.
    #[allow(clippy::too_many_arguments)]
    fn probe_dim_rows<R: AsRef<[Value]>>(
        &self,
        rows: &[R],
        stage1_cols: usize,
        prescanned: &[Option<DimMap>],
        max_emit: Option<usize>,
        observed_dim_row_bytes: &mut usize,
        env: &Env<'_>,
        storage: &dyn Storage,
    ) -> Result<Option<ResultBatch>> {
        let matched =
            self.match_dim_rows(rows, prescanned, observed_dim_row_bytes, env, storage)?;
        if matched.is_empty() {
            return Ok(None);
        }
        let dcount = self.dims.len();
        let gcount = self.dim_groups.len();
        let take = max_emit.map_or(matched.len(), |m| m.min(matched.len()));
        let mut out_cols: Vec<Column> = self
            .out_types
            .iter()
            .map(|t| Column::with_capacity(*t, take.min(OUT_BATCH_ROWS)))
            .collect();
        let mut out_held = Reservation::new(env.rc);
        for (gvals, ri) in matched.into_iter().take(take) {
            let row = rows[ri].as_ref();
            if env.rc.metered() {
                let row_b: usize = gvals
                    .iter()
                    .chain(row[dcount..stage1_cols].iter())
                    .map(value_bytes)
                    .fold(0usize, usize::saturating_add);
                out_held.grow(row_b)?;
            }
            for (i, gv) in gvals.iter().enumerate() {
                out_cols[i].try_push(gv).map_err(|e| Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: e.to_string(),
                })?;
            }
            for (j, av) in row[dcount..stage1_cols].iter().enumerate() {
                if let Some(target) = self.narrow_sums.get(j).copied().flatten() {
                    let narrowed = target.finish_sum_value(av.clone())?;
                    out_cols[gcount + j]
                        .try_push(&narrowed)
                        .map_err(|e| Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: e.to_string(),
                        })?;
                } else {
                    out_cols[gcount + j]
                        .try_push(av)
                        .map_err(|e| Error::InvalidQuery {
                            kind: rizzdb_core::QueryErrorKind::Syntax,
                            message: e.to_string(),
                        })?;
                }
            }
        }
        Ok(Some(ResultBatch::new(out_cols)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingRes {
        used: AtomicUsize,
    }
    impl rizzdb_core::ctx::Resources for CountingRes {
        fn check_cancel(&self) -> Result<()> {
            Ok(())
        }
        fn reserve(&self, bytes: usize) -> Result<()> {
            self.used.fetch_add(bytes, Ordering::Relaxed);
            Ok(())
        }
        fn release(&self, bytes: usize) {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
        }
        fn metered(&self) -> bool {
            true
        }
        fn statement_micros(&self) -> i64 {
            0
        }
        fn time_zone(&self) -> &rizzdb_core::TimeZone {
            &rizzdb_core::TimeZone::UTC
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn enum_def(
            &self,
            _id: rizzdb_core::EnumTypeId,
        ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
            None
        }
        fn random_u64(&self) -> u64 {
            rizzdb_core::ctx::default_random_u64()
        }
        fn hash_seed(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    #[test]
    fn stream_reagg_groups_retains_reservation_until_dropped() {
        let rc = CountingRes {
            used: AtomicUsize::new(0),
        };
        let mut held = Reservation::new(&rc);
        held.grow(4096).unwrap();
        assert_eq!(rc.used.load(Ordering::Relaxed), 4096);

        let out_types = [DataType::Int64];
        let groups = vec![
            (vec![Value::Int64(1)], Vec::new()),
            (vec![Value::Int64(2)], Vec::new()),
        ];
        let mut stream = stream_reagg_groups(&out_types, 1, &rc, groups, held);
        // Reservation must remain held after stream creation and across batch pulls.
        assert_eq!(rc.used.load(Ordering::Relaxed), 4096);
        let first = stream.next().unwrap().unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(rc.used.load(Ordering::Relaxed), 4096);
        assert!(stream.next().is_none());
        drop(stream);
        assert_eq!(rc.used.load(Ordering::Relaxed), 0);
    }
}
