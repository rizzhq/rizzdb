---
id: IS-w5xb
title: "Generalize PreAggJoin for AVG decomposition, filtered dimensions, and multi-dim star joins"
status: done
priority: P1
depends: []
created: 2026-12-24
closed: 2026-12-25
---

# IS-w5xb — Generalize PreAggJoin for AVG decomposition, filtered dimensions, and multi-dim star joins

## Goal

`PreAggJoin` (`crates/rizzdb-exec/src/pre_agg_join.rs`) previously applied only to single-join queries (`s.joins.len() == 1`), rejected `AVG(...)` when `GROUP BY` omitted `dim.pk`, and refused star-schema pre-aggregation whenever a dimension table carried a `WHERE` filter (`dim_filter.is_some()`). Real star-schema analytics queries (such as category-level revenue & average-price summaries, filtered-dimension rollups, and multi-dimension star joins like `fact JOIN dim1 JOIN dim2`) therefore fell back to building a full `HashJoin` over every fact row.

Generalize `PreAggJoin` with three reference-backed capabilities:
1. Algebraic `(SUM, COUNT)` Stage-1 / Stage-2 decomposition for `AVG(expr)` when `GROUP BY` omits dimension PKs, matching exact `AvgAcc` integer/float/`Decimal` precision and scale semantics.
2. Star-schema execution with filtered dimensions (`dim_filter.is_some()`), scanning small dimensions up front to build in-memory PK lookup maps and pushing selective surviving PK sets (`<= 1,024`) as semi-join key filters into Stage 1 when supported.
3. Multi-dimension star chains (`fact JOIN dim_1 ON fact.fk_1 = dim_1.pk JOIN dim_2 ON fact.fk_2 = dim_2.pk ...`), pre-aggregating `fact` by `[fk_1, ..., fk_k]` in Stage 1 and probing each dimension in Stage 2.

## References

- `refs/duckdb/src/optimizer/partial_aggregate_pushdown.cpp`: pushing partial algebraic aggregates (including `AVG` decomposed into `SUM` + `COUNT`) below joins before final Stage-2 re-aggregation.
- `refs/duckdb/src/optimizer/join_filter_pushdown_optimizer.cpp` and `refs/duckdb/src/execution/perfect_hash_join_table.cpp`: small-dimension build-side filtering with selective key/semi-join pushdown into the probe/fact side.
- `refs/postgres/src/backend/optimizer/plan/initsplan.c`: eager partial aggregation (`setup_eager_aggregation`) across star-schema joins.

## Behavior

- **`AvgAcc::push_partial` (`crates/rizzdb-core/src/types.rs`):** Combines a partial `(sum_val, count)` pair into an `AvgAcc` with exact `Int`/`Decimal` (192-bit)/`Float` precision and scale alignment, allowing Stage-2 `AVG` re-aggregation to reuse `AvgAcc::finish(input_type)`.
- **`AVG(expr)` Stage-1/Stage-2 decomposition (`crates/rizzdb-exec/src/pre_agg_join.rs`):**
  - When `GROUP BY` omits the full set of dimension PKs, `AVG(expr)` (non-`DISTINCT`, unordered) emits two Stage-1 aggregates — `SUM(expr)` (casting integer inputs to `DECIMAL(38, 0)` so Stage-1 `SUM` never overflows `i64` prematurely) and `COUNT(expr)` (preserving any `FILTER` clause) — and combines them in Stage 2 via `Stage2Agg::Avg { sum_col, count_col, input_type }` using `AvgAcc::push_partial`.
- **Filtered dimensions & small-dim pre-scan:**
  - `should_use()` permits star-schema fan-in (`fact_rows >= dim_product * 4 && dim_product <= 65_536`) even when one or more dimensions carry `dim_filter`.
  - When a dimension has `dim_filter.is_some()` in star-schema mode, Stage 2 pre-scans that small dimension table (`storage.scan`) applying `dim_filter` to build `dim_map: HashMap<SqlSetKey, Vec<Value>>` in memory: if empty, returns empty immediately without touching `fact`; if `<= 1,024` surviving PKs (for a single-dim join whose `fact_agg` is a single table scan), passes `rows_keyed` (`fact.fk IN (pk1, ...)`) into Stage 1 so `fact` can use an index; otherwise streams Stage 1 and probes `dim_map` in memory without `pk_points` round-trips.
- **Multi-dimension star joins (`s.joins.len() >= 1`):**
  - Supports arbitrary star chains `fact JOIN dim_1 ON fact.fk_1 = dim_1.pk ... JOIN dim_k ON fact.fk_k = dim_k.pk` (with `fact` at any position in `FROM` / `JOIN`s), pre-aggregating `fact` by `[fk_1, ..., fk_k]` in Stage 1 and probing each `dim_i` in Stage 2 (re-aggregating when `GROUP BY` omits any `dim_i.pk`, or streaming directly when every `dim_i.pk` is in `GROUP BY`).

## Tests

- `crates/rizzdb-query/tests/fast/sql/joins.rs::pre_agg_join_avg_filtered_dims_and_multi_dim_star_parity` and `star_schema_pre_agg_join_reagg_parity` across both `Row` and `Column` storage:
  - `AVG` Stage-1/Stage-2 decomposition on `Int64` (including `4e18` non-overflow sum), `Float64`, `Decimal(10, 2)` (exact scale parity), all-NULL groups, `FILTER (WHERE ...)`, and duplicate dimension names merging multiple PKs.
  - Filtered dimensions (`dim_filter.is_some()`): selective surviving PKs with `Aggregate::fold_keyed` semi-join pushdown, empty short-circuit, and uncommitted own writes.
  - Two-dimension star joins (`sales JOIN cats JOIN regions`) with both PK-preserving and non-PK re-aggregating `GROUP BY` verified against standard `HashJoin + HashAggregate`.
- Updated `crates/rizzdb/tests/suite/facade_and_server.rs` `HashJoin` profile test to use `COUNT(DISTINCT i.price)` so it continues exercising the `HashJoin` path now that `AVG` uses `PreAggJoin`.

## Outcome

Generalized `PreAggJoin` (`crates/rizzdb-exec/src/pre_agg_join.rs`) with `AvgAcc::push_partial` (`crates/rizzdb-core/src/types.rs`) and `Aggregate::fold_keyed` (`crates/rizzdb-exec/src/aggregate.rs`) to support `AVG` `(SUM, COUNT)` Stage-1/Stage-2 decomposition, filtered/small-dimension pre-scan with empty short-circuit and selective (`<= 1,024`) semi-join PK pushdown, and arbitrary multi-dimension star joins (`fact JOIN dim_1 ... JOIN dim_k`). Also filed planned follow-up `IS-vx20` for hierarchical roaring-bitmap level-trees. Verified with `scripts/check-closeout.py --pre-push`.

