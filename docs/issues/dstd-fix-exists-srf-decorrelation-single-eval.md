---
id: ISS-dstd
title: "Fix EXISTS+SRF decorrelation, single-eval volatile aggregate spill, typed ARRAY_POSITION, and metered sorted FOR UPDATE"
status: done
priority: P0
milestone: MS-0044
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-dstd — Fix EXISTS+SRF decorrelation, single-eval volatile aggregate spill, typed ARRAY_POSITION, and metered sorted FOR UPDATE

## Goal

Fix four SQL planner/executor correctness and resource-bound defects, guided by PostgreSQL
(`refs/postgres/src/backend/optimizer/plan/subselect.c`, `utils/adt/array_userfuncs.c`),
CockroachDB (`refs/cockroach/pkg/sql/opt/norm/rules/scalar.opt`, `decorrelate.opt`), DuckDB
(`refs/duckdb/src/execution/operator/aggregate/physical_hash_aggregate.cpp`), DataFusion
(`refs/datafusion/datafusion/physical-plan/src/sorts/sort.rs`), and SQLancer (`NoRECOracle.java`):

1. **Correlated `EXISTS` / `NOT EXISTS` + target-list SRFs (P0):** In
   `crates/rizzdb-exec/src/decorrelate.rs` (`semi_join`), reject decorrelation when
   `crate::project_set::has_srfs(sub)` is true so `WHERE EXISTS (SELECT unnest(i.arr) ...)` never
   silently drops `unnest()` and returns `TRUE` for empty arrays.
2. **Single evaluation of volatile expressions in `Aggregate::fold` (P1):** In
   `crates/rizzdb-exec/src/aggregate.rs`, prevent kernel `Overflow` or `Spill` fallback from
   re-scanning `self.input.rows(...)` from scratch (which double-executes `nextval()` / volatile
   expressions and produces wrong results); either detect volatile inputs and route directly to the
   single-pass path or transfer/materialize already-evaluated rows without re-invoking input
   expressions.
3. **Typed `ARRAY_POSITION` & checked bounds (P1):** In `crates/rizzdb-exec/src/funcs.rs` (and
   binder type propagation in `expr.rs`), compare array elements using typed SQL equality (fixing
   `TIMESTAMPTZ[]`, mixed-scale `NUMERIC[]`, and cross-numeric lookups) and use checked arithmetic
   for `s.checked_sub(lb)`.
4. **Metered sorted `SELECT ... FOR UPDATE | FOR SHARE` (P0 resource bound):** In
   `crates/rizzdb-exec/src/select.rs` (`run_locking`), charge materialized output `cols: Vec<Column>`
   against `QueryMemoryPool` via `Reservation` (matching the unsorted branch directly below it) so
   large sorted locking queries cannot bypass `query_memory_limit`.
5. **Oracles & tests:** Add SQLancer NoREC / live PostgreSQL 19 tests for correlated `EXISTS` +
   `UNNEST`/`GENERATE_SERIES`, a forced-spill `nextval()` / `currval()` delta oracle for
   aggregates, typed `ARRAY_POSITION` PG19 tests, and a `QueryMemoryPool` cap test for sorted
   `SELECT ... FOR UPDATE`.

## Outcome

- **Correlated `EXISTS` / `NOT EXISTS` + target-list SRFs (`crates/rizzdb-exec/src/decorrelate.rs`,
  `crates/rizzdb-sql/src/{decorrelate,ir}.rs`):** Guarded both the executor `semi_join` decorrelator
  (`project_set::has_srfs(sub)`) and the binder filter decorrelator (`contains_srf`) so subqueries
  containing target-list set-returning functions (`UNNEST`, `GENERATE_SERIES`,
  `GENERATE_SUBSCRIPTS`) are never decorrelated into a semi-join that drops the SRF. Also wired
  target-list `GENERATE_SERIES` type inference via `DataType::generate_series_type` in `ir.rs`.
- **Single-pass volatile `Aggregate::fold` (`crates/rizzdb-exec/src/aggregate.rs`):** Detected
  volatile function calls (`NEXTVAL`, `SETVAL`, `CURRVAL`, `LASTVAL`, `RANDOM`, `GEN_RANDOM_UUID`)
  on `self.input` and routed directly to single-pass `fold_spilled` (when metered and spillable) or
  non-spilling `fold_rows`, eliminating double evaluation on kernel `Overflow` or `Spill` retries.
- **Typed `ARRAY_POSITION` & checked bounds (`crates/rizzdb-exec/src/{expr,funcs}.rs`):** Passed
  the array's element `DataType` from `expr.rs` into `eval_array_position`, comparing elements via
  `DataType::parse_array_element` + `safe_sql_cmp` (fixing `TIMESTAMPTZ[]`, mixed-scale `NUMERIC[]`,
  and cross-numeric lookups) and using `s.checked_sub(lb)` so extreme start bounds never overflow.
- **Metered sorted `SELECT ... FOR UPDATE/SHARE` (`crates/rizzdb-exec/src/select.rs`):** Charged
  materialized output rows in the sorted `run_locking` branch against `QueryMemoryPool` via
  `Reservation` and retained the reservation in `HeldLockingBatches` until emitted batches are
  consumed (for both sorted and unsorted locking branches).
- **Verification:** Added `volatile_aggregate_spill_and_overflow_evaluate_nextval_once` and
  `sorted_select_for_update_enforces_query_memory_pool_and_exists_srf_norec_and_array_pos`
  (`rizzdb-query::fast`), plus live PostgreSQL 19 regressions in `tests/pg_regress/{subselect,arrays}.sql`.
  Verified with full `scripts/check-closeout.py --pre-push`.

