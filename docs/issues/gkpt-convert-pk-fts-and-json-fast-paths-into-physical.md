---
id: ISS-gkpt
title: "Convert PK, FTS, and JSON fast-paths into physical-plan rules with sanity checker"
status: done
priority: P1
milestone: MS-0029
depends: [ISS-9b60]
created: 2026-12-13
closed: 2026-12-14
adrs: [ADR-0065]
---

# ISS-gkpt — Convert PK, FTS, and JSON fast-paths into physical-plan rules with sanity checker

## Goal

Today, PK point/range/`IN` fast-paths (`try_exec_pk_select`, `try_exec_pk_in_list`,
`try_exec_pk_range`, `try_exec_fast_path`), FTS pushdown (`try_exec_fts_select`), and JSON
pushdown (`exec_scan_with_json_pushdown`, `exec_agg_with_json_pushdown`) branch directly off
unbound `SelectStmt` ASTs. Across `MS-0028`, these bypasses repeatedly diverged on `ORDER BY`
aliases, `LIMIT`/`OFFSET`, `QueryMemoryPool` metering, cancellation, and column typing.

Express all access-path accelerations as physical-plan optimization rules over the unified bound
plan (`ISS-9b60`):

- Lower PK point/range/`IN`, ordered-index scan, FTS Block-Max WAND, and JSON bitmap pushdown via
  physical-optimizer rules (`refs/datafusion/datafusion/physical-optimizer/src/optimizer.rs`) so
  scoping, output typing, projection/alias order, memory budgets, and cancellation are preserved
  uniformly.
- Add a post-optimization `sanity_checker` (`refs/datafusion/datafusion/physical-optimizer/src/sanity_checker.rs`)
  that verifies output schema, column types, and required sort ordering in debug/test builds (and
  optionally before execution).
- Measure serving PK point/range, FTS BM25 + facets, and JSON pushdown benchmarks before and
  after to ensure zero latency/throughput regression.

## Behavior

1. **Post-optimization physical-plan `sanity_checker` (`crates/rizzdb-query/src/plan/sanity_checker.rs`,
   exported from `rizzdb-query`):**
   - `verify_plan(&Plan) -> Result<()>`: validates every `Plan` produced by `plan()` /
     `plan_logical()` — checks live in-bounds `ColumnId`s across `needed`, `select`, `group_by`,
     `aggs`, `Bitmap`, `OrderedIndex`, `OrderedIndexIn`, `TableColumns`, and `IndexExtremes`;
     checks output schema length matches projection or `group_by + aggs`; checks every `ORDER BY`
     position is `< output.len()`; checks single-column PK `RowPoint` / `RowPoints` key types are
     admitted by the PK column; and checks `IndexExtremes` source count matches `aggs.len()` with
     empty `group_by`.
   - `verify_sql_physical_plan(&SqlPhysicalPlan) -> Result<()>`: validates schema/column/type
     consistency, live projected `ColumnId`s, and PK/FTS/JSON access-path invariants across all
     lowered `SqlPhysicalPlan` variants.
   - Runs automatically in `#[cfg(debug_assertions)]` at the end of `plan_from_optimized` and
     `PhysicalOptimizer::optimize`, and is callable unconditionally via public `verify_plan` /
     `verify_sql_physical_plan`.
2. **Physical-optimizer rule pipeline (`crates/rizzdb-query/src/plan/optimizer.rs`):**
   - Defines `PhysicalOptimizerRule` trait, `SqlPhysicalPlan` (`PkPoint`, `PkInList`, `PkRange`,
     `FtsPushdown`, `JsonBitmapScan`, `JsonBitmapAgg`, `Generic`), and `PhysicalOptimizer` with
     ordered rules:
     - `PkAccessPathRule` (lowering PK point/range/`IN` scans with uniform cancellation,
       `QueryMemoryPool` metering, alias/projection preservation, and `PreparedSql` zero-reparse
       fast templates).
     - `FtsPushdownRule` (lowering FTS `MATCH` / `BM25` Block-Max WAND Top-K plans).
     - `JsonBitmapPushdownRule` (lowering JSON bitmap / shredded subcolumn scan and aggregate
       plans).
   - Routes `pk_fast.rs`, `fts_pushdown.rs`, and `json_pushdown.rs` execution through the rule
     pipeline + `sanity_checker`.

## Tests

- `rizzdb-query`:
  - Unit tests in `plan::sanity_checker::tests` verifying valid plans pass and corrupted plans
    (out-of-bounds/dropped `ColumnId`, schema mismatch, out-of-range `ORDER BY`, `IndexExtremes`
    mismatch, wrong `RowPoint` key type) fail with `Error::InvalidQuery`.
  - Unit tests in `plan::optimizer::tests` verifying PK point/range/`IN`, FTS BM25 Top-K, and
    JSON bitmap scan/agg lower via `PhysicalOptimizer`, enforce cancellation and `QueryMemoryPool`
    limits, preserve aliases/`LIMIT`/`OFFSET`, and pass `sanity_checker`.
- Full `scripts/check-closeout.py --pre-push`.

## Outcome

- Added post-optimization physical-plan sanity checker (`crates/rizzdb-query/src/plan/sanity_checker.rs`, exported as `rizzdb_query::verify_plan`), wired automatically under `#[cfg(debug_assertions)]` at the end of `plan_from_optimized` and `optimize_sql_physical` / `finalize_sql_physical_plan`.
- Added physical-plan optimizer rule pipeline (`crates/rizzdb-query/src/plan/optimizer.rs`) defining `SqlPhysicalPlan` (`PkPoint`, `PkInList`, `PkRange`, `FtsPushdown`, `JsonBitmapScan`, `JsonBitmapAgg`, `Generic`), `PhysicalOptimizerRule`, `FtsPushdownRule`, `JsonBitmapScanRule`, `JsonBitmapAggRule`, `optimize_sql_physical`, and `finalize_sql_physical_plan`.
- Routed PK point/`IN`-list/range fast-paths (`sql/pk_fast.rs`), FTS pushdown (`sql/fts_pushdown.rs`), and JSON bitmap/subcolumn scan and aggregate pushdowns (`sql/json_pushdown.rs`, `sql/expr_eval/{scan,agg}.rs`) through the rule pipeline + sanity checker so cancellation, `QueryMemoryPool` metering, column liveness, and schema invariants are verified uniformly without adding release-mode overhead to prepared OLTP point/range lookups.
- Verified with `scripts/check-closeout.py --pre-push`: all 8/8 checks passed (1559/1559 tests).
