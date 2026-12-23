---
id: ISS-dstd
title: "Fix EXISTS+SRF decorrelation, single-eval volatile aggregate spill, typed ARRAY_POSITION, and metered sorted FOR UPDATE"
status: planned
priority: P0
milestone: MS-0044
depends: []
created: 2026-12-23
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
