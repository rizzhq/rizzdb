---
id: ISS-a1d5
title: "Randomized SQL differential oracle against SQLite with ALTER TABLE, JSON, FTS, and never-panics invariant"
status: done
priority: P1
milestone: MS-0009
depends: [ISS-5we3]
created: 2026-12-09
closed: 2026-12-10
---

# ISS-a1d5 — Randomized SQL differential oracle against SQLite with ALTER TABLE, JSON, FTS, and never-panics invariant

## Goal

Close the SQL verification blind spot identified by all three 2026-12-09 reviews
([Fable](../reviews/2026-12-09-fable.md), [Carbon](../reviews/2026-12-09-carbon.md)):

- Today `tests/model` generates only single-table `BoundQuery` predicates over scalar columns, and
  the SQLite differential consists of 55 hand-written queries over static schemas. Every SQL P0
  defect (`DROP COLUMN` + `JOIN`, mixed-scale `Decimal` in `CASE`, `IN (SELECT ...)`, `NULLIF`
  type-mismatch panics, CTE inlining, JSON/FTS pushdown divergence) escaped CI because no
  randomized harness exercises SQL strings end to end.
- Build a deterministic, seed-driven (`rizzdb_seed`) grammar-based SQL generator and differential
  oracle in `tests/diff/`:
  - Generates schemas and histories including `ALTER TABLE ADD/DROP COLUMN`, `JOIN` (inner/left/
    cross), CTEs, subqueries (`IN`, `EXISTS`, scalar), `CASE`/`COALESCE`/`NULLIF`, `Decimal`
    mixed scales, `JSON` (including floats, `-0.0`, `u64 > i64::MAX`, nested objects, arrays)
    across memtable, flush, and compaction, and `FTS` / `bm25()`.
  - Compares RizzDB (row and column storage, indexed and unindexed) against SQLite (and against an
    unoptimized scan oracle for RizzDB-specific features like FTS/JSON facets), checking both
    **all output columns** and **wire/column types** (including empty results and `LIMIT 0`).
  - Generates intentionally ill-typed, deeply nested, and malformed SQL statements asserting a
    strict **"never panics, never exceeds memory/time budget"** invariant (errors must be clean
    `Err(...)`).
  - Keeps a compact deterministic smoke case in `tests/fast` (`< 1 s`) and runs deep randomized
    sweeps in `tests/diff` (`nightly.yml` + release differentials).

When this closes: the randomized SQL differential and never-panics suite runs in both fast smoke
mode and deep `tests/diff` / release-differential mode, reproduces deterministically via
`RIZZDB_SEED`, and covers `ALTER TABLE`, `JOIN`, `Decimal`, `JSON`, and `FTS`.

## Behavior

- **Shared seed-driven SQL differential & adversarial harness
  (`crates/rizzdb-query/tests/sql_oracle_harness/mod.rs`):**
  - Driven by `rizzdb_seed` (`RIZZDB_SEED` reproduces any single failing seed; `for_each_seed` and
    `fixed_seeds` drive random and regression sweeps).
  - **Multi-phase schema & storage lifecycle per seed:**
    1. Creates relational + semi-structured tables (`customers`, `orders`, `catalog`) across
       **RizzDB Row (`RowStorage::Lsm`)**, **RizzDB Column (`RowStorage::Column`)**, an
       **Unoptimized Scan Oracle** (`ScanOnlyReader` over `RowStorage::Reference` with
       `Maintenance::Manual`, disabling all ordered/bitmap/JSON-bitmap index pushdowns, PK fast
       paths, zone maps, and `JsonShredded` subcolumns, and evaluating FTS via
       `fts_scan_fallback`), and a persistent **SQLite 3** oracle process (for the
       SQLite-compatible subset).
    2. Exercises randomized `INSERT` / `UPDATE` (with arithmetic) / `DELETE`, queries in memtable,
       flushes via SQL `CHECKPOINT`, builds `ORDERED` (ASC/DESC/composite), scalar `BITMAP` (with
       `BANDS`), `JSON BITMAP`, and `FULLTEXT` indexes, evolves schemas via
       `ALTER TABLE ADD COLUMN ... DEFAULT ...` and `ALTER TABLE DROP COLUMN ...` (shifting physical
       vs. live column slots across joined tables), writes post-`ALTER` mutations, queries the
       mixed L0 + memtable state, runs SQL `COMPACT TABLE` (rewriting into deep row groups and
       `Encoding::JsonShredded`), applies post-compaction delta writes, and queries again.
  - **Generated SQL query families:**
    - Portable relational queries cross-checked 4 ways (`RizzRow` == `RizzColumn` ==
      `UnoptimizedScanOracle` == `SQLite 3`): `INNER` / `LEFT` / `CROSS JOIN` (including over
      tables with added and dropped columns), `WITH` CTEs (1–2 CTEs with column aliases and joins),
      subqueries (`[NOT] IN (SELECT ...)` with `NULL`s and empty sets, `[NOT] EXISTS (SELECT ...)`,
      scalar `(SELECT MIN/MAX(...) ...)`), `CASE` (searched and simple), `COALESCE`, `NULLIF`,
      arithmetic, `LOWER`/`UPPER`/`TRIM`/`LENGTH`/`SUBSTR`/`ABS`, `LIKE`/`BETWEEN`/`IS [NOT] NULL`,
      3VL `AND`/`OR`/`NOT`, `GROUP BY`, `HAVING`, `COUNT`/`SUM`/`AVG`/`MIN`/`MAX` (including
      `DISTINCT`), `ORDER BY` (columns, ordinals, aggregates, expressions, `ASC`/`DESC`), and
      `LIMIT`/`OFFSET` (including `LIMIT 0` and empty results).
    - Typed RizzDB extension queries cross-checked across `RizzRow` == `RizzColumn` ==
      `UnoptimizedScanOracle` across memtable, `CHECKPOINT`, and `COMPACT TABLE`:
      - Mixed-scale `Decimal` (`DECIMAL(10, 2)` vs. `DECIMAL(14, 4)` in comparisons, `CASE`,
        `COALESCE`, `NULLIF`, `IN (SELECT ...)`, `GROUP BY`, `SUM`/`MIN`/`MAX`, `ORDER BY`).
      - `JSON` (`->`, `->>`, dot-path `col.key`, `JSON_EXTRACT`, `JSON_TEXT`, `JSON_INT`,
        `JSON_FLOAT`, `JSON_BOOL`, `CAST` / `::TYPE`) over nested objects, arrays, explicit JSON
        `null`, mixed-type paths, `-0.0`, and `u64 > i64::MAX` (`18446744073709551615`).
      - `FTS` and `bm25()` (`fts_match`, `MATCH (...) AGAINST (...)`, `NOT fts_match(...)`,
        `ORDER BY bm25() DESC, id ASC LIMIT k`, residual `WHERE` conjuncts, aggregates, `LIMIT 0`).
  - **Full column & wire-type checking:**
    - Every query asserts exact agreement of all output rows, column names, `DataType`, and
      PostgreSQL wire OIDs (`DataType::pg_oid()`) across `RizzRow`, `RizzColumn`, and
      `UnoptimizedScanOracle`, checks consistency with `PreparedSql::describe`, and verifies that
      `LIMIT 0` / empty results preserve identical column names, `DataType`s, and wire OIDs.
  - **Adversarial never-panics & budget-escape generator:**
    - Generates ill-typed expressions (`NULLIF`/`COALESCE`/`CASE`/`IN` type mismatches, incompatible
      comparisons, bad casts, invalid JSON/Decimal/Date/Timestamp literals, divide-by-zero and
      `i64::MIN` overflow, nested aggregates, invalid FTS/JOIN combinations, maintenance inside
      `BEGIN`), deep AST nesting (`> MAX_EXPR_DEPTH`, `> MAX_ARITH_CHAIN`, 1,000-term `AND`/`OR`
      chains, deep subqueries/CTEs), token/byte mutations, and multi-way `CROSS JOIN` bombs run
      under a tight `QueryMemoryPool` and cooperative `with_query_control` deadline — asserting `0`
      panics, `0` leaked pool bytes (`pool.used() == 0`), and clean `Err(...)` enforcement.

## Tests

- Fast deterministic smoke (`< 1 s` in `[profile.ci]`):
  `crates/rizzdb-query/tests/fast/sql_oracle_smoke.rs` (`randomized_sql_differential_smoke`,
  `adversarial_sql_never_panics_and_respects_budgets_smoke`, and
  `mixed_scale_decimal_and_limit_zero_type_regressions`).
- Deep multi-seed differential & adversarial sweeps in `crates/rizzdb-query/tests/diff/sql_oracle.rs`
  (wired into `.config/nextest.toml` `[profile.differentials]` for release-mode differential
  verification as well as full workspace / `nightly.yml` / `lsm-tiny` runs).

## Outcome

- Added the seed-driven (`rizzdb_seed`) grammar-based SQL differential and adversarial harness in
  `crates/rizzdb-query/tests/sql_oracle_harness/mod.rs`, fast sub-second CI smoke tests in
  `crates/rizzdb-query/tests/fast/sql_oracle_smoke.rs`, and deep multi-seed sweeps in
  `crates/rizzdb-query/tests/diff/sql_oracle.rs` (registered in `.config/nextest.toml`
  `[profile.differentials]`).
- Every differential seed drives `RowStorage::Lsm`, `RowStorage::Column`, an unoptimized scan oracle
  (`ScanOnlyReader` over `RowStorage::Reference` with `Maintenance::Manual`, hiding all secondary
  indexes, PK fast paths, zone maps, and `JsonShredded` subcolumns and routing FTS through
  `fts_scan_fallback`), and SQLite 3 across memtable writes, `CHECKPOINT`, secondary `ORDERED` /
  `BITMAP` (with `BANDS`) / `JSON BITMAP` / `FULLTEXT` index builds,
  `ALTER TABLE ADD/DROP COLUMN`, post-`ALTER` mutations, and `COMPACT TABLE`, checking all output
  values, column names, `DataType`s, `pg_oid()` wire types, `PreparedSql::describe`, and `LIMIT 0`
  type preservation; the adversarial generator exercises ill-typed, malformed, deeply nested, and
  multi-way `CROSS JOIN` queries under `QueryMemoryPool` + cooperative deadlines with `0` panics and
  `0` leaked budget bytes.
- Uncovered and fixed two real SQL engine bugs on the first oracle runs:
  1. **Mixed-scale `Decimal` SQL comparisons (`ADR-0026`):** `safe_sql_cmp`, `InValueSet::eval`,
     and `binder.rs` rejected mixed-scale `Decimal` comparisons before reaching rescaling logic, and
     `Decimal::rescale` rejected lossless trailing-zero narrowing. Added `Decimal::cmp_mixed` (exact
     128-bit rescaling), lossless trailing-zero narrowing in `Decimal::rescale`, `Value::sql_cmp` /
     `Value::sql_cmp_mixed` support, lossless literal coercion + `DataType::comparable` guards on
     hash-join equijoin keys (`binder.rs`) and `cmp_typed` (`kernels.rs`), and `Json` ordering
     rejection in `expr_eval.rs`.
  2. **`PreparedSql::describe` / `LIMIT 0` vs. runtime `DataType` divergence:** `describe.rs`
     previously inspected only the first `CASE` branch or `COALESCE` argument, while `expr_eval.rs`
     and `fts_pushdown.rs` overwrote declared column precisions (such as `DECIMAL(10, 2)`) with
     literal `DECIMAL(18, s)` types on non-empty results. Reconciled all branches in `describe.rs`
     via `DataType::common_type` (`NULLIF`/`ABS` taking their first argument) and initialized
     expression/FTS/aggregate output metadata statically up front while preserving wider inferred
     `Decimal` scales in `reconcile_result_columns`.
- Verified with `check-closeout.py --differentials` (`131/131` release differentials),
  `RIZZDB_LSM_TINY=1` `sql_oracle`, `RIZZDB_STORAGE=column` `sql_oracle_smoke`, script unit tests
  (`245/245`), and `check-closeout.py --fast` (`1,340/1,340` passed, `0` tests `>= 1.0 s`).
