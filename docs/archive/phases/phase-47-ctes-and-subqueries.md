# Phase 47 — CTEs (`WITH ... AS (...)`) & Subqueries (completing `S1`)

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `S1` ("Core SQL parser, binder, executor & DDL/DML")

## Goal

Complete the remaining `S1` SQL frontend scope without external dependencies:
- Non-recursive Common Table Expressions: `WITH cte [(c1, c2)] AS (SELECT ...) [, ...] SELECT ...`
  (including chained CTEs and joining CTEs with base tables)
- Derived tables in `FROM (SELECT ...) [AS alias]` and `JOIN (SELECT ...) [AS alias] ON ...`
- Expression subqueries: `expr [NOT] IN (SELECT ...)`, `[NOT] EXISTS (SELECT ...)`, and scalar
  subqueries `(SELECT ...)` in `SELECT` / `WHERE` / `HAVING` (with `$N` parameter support)

## Work items

1. **Parser (`crates/rizzdb-query/src/sql/parser.rs`):**
   - Add `CteDef { name, columns, query }` and `ctes: Vec<CteDef>` to `SelectStmt`, parsing
     `WITH name [(cols)] AS (SELECT ...) [, ...] SELECT ...` (also inside `EXPLAIN`).
   - Add `subquery: Option<Box<SelectStmt>>` to `TableRef` for derived tables in `FROM` and `JOIN`.
   - Add `SqlExpr::InSubquery { expr, subquery, negated }`, `SqlExpr::Exists { subquery, negated }`,
     and `SqlExpr::ScalarSubquery(Box<SelectStmt>)` with recursion-depth enforcement.
2. **Virtual Reader & Subquery Materializer (`crates/rizzdb-query/src/sql/subquery.rs`):**
   - Implement `VirtualReader<'a, R: Reader>` overlaying materialized CTEs and derived tables as
     virtual `TableDef`s (so the existing binder, optimizer, join executor, and expression
     evaluator work uniformly over real tables, CTEs, and derived tables).
   - Materialize `InSubquery` (with exact 3VL `NULL` semantics), `Exists`, and `ScalarSubquery`
     (enforcing 1-column and ≤1-row cardinalities) recursively before outer execution.
3. **Executor & `PreparedSql` (`crates/rizzdb-query/src/sql/mod.rs`, `binder.rs`, `expr_eval.rs`, `plan.rs`):**
   - Wire `subquery::exec_select_with_subqueries` into `exec_select`, guard `PreparedSql`
     fast paths when CTEs or subqueries are present, and guard `plan::pk_range` for virtual
     tables with empty `primary_key`.
   - Propagate `$N` parameter counting and substitution into CTEs, derived tables, and expression
     subqueries.
4. **Tests (`crates/rizzdb-query/tests/sql.rs`):**
   - End-to-end tests for single & chained CTEs, CTE + table joins, CTE column aliases, derived
     tables in `FROM`/`JOIN`, `IN (SELECT ...)` / `NOT IN (SELECT ...)` (including empty & `NULL`
     3VL), `EXISTS` / `NOT EXISTS`, scalar subqueries (0 rows → `NULL`, 1 row → value, >1 row →
     `Error::InvalidQuery`), and parameterized `PreparedSql`.

## Exit criteria

1. All 4 work items implemented (zero `unsafe`, zero new dependencies) with comprehensive tests.
2. Workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`,
   `doctest`, `rizzdb-query` & `rizzdb` CI tests, `RIZZDB_STORAGE=column`, and
   `scripts/check-bench-plain.py`).
3. Mark `S1` as **Done** in [docs/roadmap.md](../../roadmap.md).

## Outcome

- Shipped all 4 work items with zero `unsafe` and zero new dependencies, completing `S1`:
  - `VirtualReader` overlay supports single & chained CTEs (`WITH ... AS (...)`, explicit column
    lists) and derived tables (`FROM`/`JOIN (SELECT ...)`) across the full planner/join/expression
    pipeline without duplicating relational operators.
  - Expression subqueries (`[NOT] IN (SELECT ...)`, `[NOT] EXISTS (SELECT ...)`, and scalar
    `(SELECT ...)`) materialize with exact 3VL `NULL` semantics, cardinality checks, and `$N`
    parameter support via `PreparedSql`.
- Local checks passed: `cargo fmt --all --check`, both `cargo clippy` commands (`-D warnings`),
  `cargo xtask check-disallowed`, `cargo doc --workspace --no-deps`, `cargo test --doc`,
  `rizzdb-query` + `rizzdb` CI tests (104/104), `RIZZDB_STORAGE=column`, and
  `scripts/check-bench-plain.py`. Local checks only; hosted CI not yet observed.
