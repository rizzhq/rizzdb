---
id: IS-an5m
title: "Vectorize PreAggJoin Stage-1 AVG sum without per-row Decimal cast"
status: done
priority: P1
depends: []
created: 2026-12-25
closed: 2026-12-25
---

# IS-an5m — Vectorize PreAggJoin Stage-1 AVG sum without per-row Decimal cast

## Goal

Live `EXPLAIN ANALYZE` on the 1M-row demo `products JOIN categories GROUP BY c.name`
query (`AVG(p.price_cents)`) showed `Total: 662.7 ms` with `scan: 41.6 ms`,
`aggregate: 15.8 ms`, and `(other): 604.7 ms`. The 604.7 ms overhead came from
`PreAggJoin` wrapping integer Stage-1 `AVG` sums in
`CAST(price_cents AS DECIMAL(38, 0))`, which defeated vectorized projection
(`CompiledExpr::Row` fallback) and bypassed `Aggregator`'s `Int64` kernel.

Accumulate integer `PreAggJoin` Stage-1 `AVG` sums natively in `i128` inside
`Aggregator` (`Kernel` / `SparseGroups` / `Sums`) and `AggState`, widening to
`Decimal(38, 0)` only once per group at finalization instead of casting every row.

## References

- `refs/duckdb/extension/core_functions/aggregate/algebraic/avg.cpp`
  (`IntegerAverageOperation`, `AvgState<hugeint_t>` — native integer accumulation
  in 128-bit state with zero per-row cast, finalized per group).
- `refs/clickhouse/src/AggregateFunctions/AggregateFunctionAvg.h`
  (`AggregateFunctionAvg` — native integer accumulation without per-row input
  conversion).

## Outcome

- Added `aggregate::plan_from_parts_with_widened` in
  `crates/rizzdb-exec/src/aggregate.rs` and allowed integer `AggFunc::Sum` with
  `Decimal(38, 0)` output type in `kernel_query` so Stage-1 pre-aggregation stays
  on `Aggregator`'s vectorized `Kernel` / `SparseGroups` fast path.
- Updated `Aggregator::finish` and `finish_sparse_columns`
  (`SparseGroups::One`, `Two`, `Many`, and general `Sums`) in
  `crates/rizzdb-exec/src/aggregator.rs` to finalize widened integer sums directly
  from `i128` to `Decimal(38, 0)` once per group.
- Added `AggState::with_widened_int_sum` in `crates/rizzdb-exec/src/agg.rs` and
  wired `Aggregate::make_agg_states` / `make_agg_states_non_distinct` across
  `fold_rows`, `fold_spilled`, `try_fold_partition`, and `SortedAggIter`.
- Removed the per-row `TypedExpr::Cast` wrapper in
  `crates/rizzdb-exec/src/pre_agg_join.rs`.
- Added `pre_agg_join_vectorized_int_avg_no_cast_and_spill_parity` in
  `crates/rizzdb-query/tests/fast/sql/joins.rs` covering `SparseGroups::{One,Two,Many}`,
  `Int16`/`Int32`/`Int64`, NULLs, `FILTER`, tight-memory spill, and `i64::MAX`
  non-overflow parity across `row` and `column` storage.
- Verified with `scripts/check-closeout.py --pre-push`.
