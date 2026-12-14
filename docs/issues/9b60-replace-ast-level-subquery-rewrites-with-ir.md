---
id: ISS-9b60
title: "Replace AST-level subquery rewrites with IR decorrelation and split SQL execution monoliths"
status: done
priority: P1
milestone: MS-0029
depends: [ISS-17np]
created: 2026-12-13
closed: 2026-12-14
adrs: [ADR-0065]
---

# ISS-9b60 — Replace AST-level subquery rewrites with IR decorrelation and split SQL execution monoliths

## Goal

In `MS-0028`, `crates/rizzdb-query/src/sql/subquery.rs` (4,889 LOC, 14 commits),
`expr_eval.rs` (6,426 LOC, 15 commits), and `sql/mod.rs` (5,061 LOC, 19 commits) generated the
largest share of silent wrong-result P0s — especially around AST string rewrites (`__corr_N`
synthetic columns, derived-table alias shadowing, `JOIN ON` predicate lifting, and `UNION` /
`GROUP BY` / `HAVING` routing).

Move subquery unnesting and query execution onto the typed bound IR from `ISS-17np`:

- Replace AST-level string rewriting for correlated subqueries, derived tables, CTEs, and set
  operations with algebraic IR decorrelation over `SlotId`-bound plans
  (`refs/datafusion/datafusion/optimizer/src/decorrelate.rs` and
  `refs/duckdb/src/planner/subquery/flatten_dependent_join.cpp`).
- Unify scalar/aggregate/join execution under one expression evaluator (vectorized fast-path
  with row-level fallback sharing identical typed IR semantics) and split `expr_eval.rs`,
  `subquery.rs`, and `sql/mod.rs` into focused, single-responsibility modules.
- Preserve 100% pass rate on all `pg_regress`, live PG 16, ORM, SQLancer, and SLT suites.

## Behavior

1. **Algebraic IR decorrelation (`crates/rizzdb-sql/src/decorrelate.rs`, re-exported from `rizzdb-sql`):**
   - Operates directly on `BoundSelect` and `TypedExpr` (`SlotId` / `ColumnBinding`) with zero
     string column lookups or synthetic `__corr_N` column rewrites.
   - Extracts correlated equijoin predicates (`inner_slot = outer_slot`, supporting multi-key `AND`
     conjunctions) plus uncorrelated inner residual filters (`depth == 0`) for:
     - `EXISTS` / `NOT EXISTS` -> `DecorrelatedFilter::HashSemiAnti` (`O(outer + inner)` single-pass
       hash semi/anti join keyed by `SqlSetKey`).
     - `lhs [NOT] IN (SELECT ...)` -> `DecorrelatedFilter::HashInSubquery` (`O(outer + inner)`
       grouped `InValueSet` lookup preserving 3-valued `NULL` semantics).
     - Correlated scalar aggregates `(SELECT AGG(arg) FROM inner WHERE inner.k = outer.k ...)` ->
       `DecorrelatedScalarAgg` (`O(outer + inner)` single-pass hash grouped aggregation with exact
       empty-group defaults: `0` for `COUNT`, `NULL` for `SUM`/`AVG`/`MIN`/`MAX`).
   - Preserves clean fallback to general correlated evaluation for non-equi predicates, `OR` across
     correlation, `LIMIT`/`OFFSET`, `HAVING`, `UNION`, and multi-level outer references.
2. **SlotId-indexed decorrelation execution (`crates/rizzdb-query/src/sql/subquery/decorrelate.rs`):**
   - Executes `DecorrelatedFilter` and `DecorrelatedScalarAgg` plans directly over materialized
     outer/inner rows using `SlotId` coordinates, `SqlSetKey` hashing, and `eval_typed_expr`,
     avoiding per-row AST cloning and string substitution for decorrelatable queries while keeping
     100% parity on all edge cases (NULL keys, `NaN`, empty inner tables, `NOT IN` with NULLs,
     mixed numeric keys `Int64`/`Decimal`/`Float64`).
3. **Split the three SQL execution monoliths into focused, single-responsibility modules:**
   - `crates/rizzdb-query/src/sql/expr_eval/` -> `mod.rs`, `funcs.rs`, `agg.rs`, `scan.rs`.
   - `crates/rizzdb-query/src/sql/subquery/` -> `mod.rs`, `decorrelate.rs`.
   - `crates/rizzdb-query/src/sql/` -> `mod.rs`, `dml.rs`, `ddl.rs`, `pk_fast.rs`.

## Tests

- `rizzdb-sql`:
  - Unit tests in `decorrelate.rs` verifying `EXISTS`, `NOT EXISTS`, `IN`, `NOT IN`, multi-key
    correlated `AND`, correlated scalar `COUNT`/`SUM`/`MAX` decorrelation, and rejection/fallback
    on non-equi predicates, `OR`, `LIMIT`, `HAVING`, and `UNION`.
- `rizzdb-query`:
  - Parity tests comparing decorrelated `EXISTS`, `NOT EXISTS`, `IN`, `NOT IN` (with `NULL`s),
    mixed numeric keys (`Int64`/`Decimal`/`Float64`), empty inner tables, and correlated scalar
    aggregates against non-decorrelated SQL results, plus large-table linear-scaling sanity test.
- Full `scripts/check-closeout.py --pre-push` and `scripts/check-closeout.py --differentials`.

## Outcome

- Added algebraic IR subquery decorrelation in `crates/rizzdb-sql/src/decorrelate.rs`
  (`CorrEquiKey`, `DecorrelatedFilter::{HashSemiAnti, HashInSubquery}`, `DecorrelatedScalarAgg`,
  `try_decorrelate_filter`, `try_decorrelate_scalar_agg`), operating directly over `SlotId`-bound
  `BoundSelect` / `TypedExpr` without AST string substitution or `__corr_N` rewrites.
- Fixed PostgreSQL `ORDER BY` output-alias precedence over `FROM` columns in
  `crates/rizzdb-sql/src/ir.rs`.
- Added `SlotId`-indexed `O(outer + inner)` hash semi/anti/in-map/grouped-agg execution in
  `crates/rizzdb-query/src/sql/subquery/decorrelate.rs` (metered by `QueryMemoryPool` and
  supporting derived tables inside decorrelated subqueries via `exec_in_virtual`).
- Split all three SQL execution monoliths into focused single-responsibility modules:
  - `crates/rizzdb-query/src/sql/expr_eval/{mod.rs, funcs.rs, agg.rs, scan.rs}`
  - `crates/rizzdb-query/src/sql/subquery/{mod.rs, virtual_reader.rs, decorrelate.rs, correlated.rs}`
  - `crates/rizzdb-query/src/sql/{mod.rs, ddl.rs, dml.rs, pk_fast.rs}`
- Verification: `scripts/check-closeout.py --pre-push` passed 8/8 steps (1557/1557 tests) and
  `scripts/check-closeout.py --differentials` passed 356/356 release oracle tests.


