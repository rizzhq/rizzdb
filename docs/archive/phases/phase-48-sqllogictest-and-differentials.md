# Phase 48 — `sqllogictest` SQL corpus & differential verification (`S2`)

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `S2` ("SQL verification corpus")

## Goal

Build a comprehensive, zero-dependency `sqllogictest`-style verification suite and differential
oracle harness covering the complete `S1` SQL frontend across all storage backends (`Reference`,
`Lsm`, `Column`):
- Minimal zero-dependency `.slt` parser & runner (`statement ok`, `statement error`,
  `query <types> [rowsort|nosort]`) executed against all three storage authorities
- Structured `.slt` corpus files covering DDL/DML, 3VL predicates, joins/aggregates/`HAVING`,
  and expressions/`CASE`/functions/CTEs/subqueries
- Randomized SQL differential test against `rizzdb-model` (seedable via `RIZZDB_SEED`)
- Cross-engine differential test comparing RizzDB SQL against SQLite 3 (via stdlib Python
  `sqlite3`, zero extra crates) across joins, `GROUP BY`/`HAVING`, `DISTINCT`/`OFFSET`, 3VL
  `IN`/`BETWEEN`/`LIKE`, `CASE WHEN`, scalar functions, CTEs, and subqueries

## Work items

1. **`.slt` Corpus (`crates/rizzdb-query/tests/slt/*.slt`):**
   - `01_crud_and_ddl.slt`
   - `02_predicates_and_3vl.slt`
   - `03_joins_aggregates_and_having.slt`
   - `04_expressions_ctes_and_subqueries.slt`
2. **`.slt` Runner & Differential Harness (`crates/rizzdb-query/tests/sqllogictest.rs`):**
   - Zero-dependency `.slt` runner executing all 4 corpus files on `Reference`, `Lsm`, and
     `Column` storage engines.
   - Randomized SQL-vs-`rizzdb-model` differential test (`RIZZDB_SEED` reproducible).
   - Cross-engine SQL-vs-SQLite differential test comparing 31 SQL queries (DDL/DML setup +
     joins, aggregates, `HAVING`, `DISTINCT`, `LIMIT`/`OFFSET`, 3VL `IN`/`BETWEEN`/`LIKE`,
     `CASE WHEN`, scalar functions, CTEs, derived tables, and subqueries) cell-by-cell.

## Exit criteria

1. All 4 `.slt` corpus files pass on `Reference`, `Lsm`, and `Column` storage engines.
2. Randomized SQL-vs-`rizzdb-model` and SQL-vs-SQLite differential tests pass with zero
   discrepancies.
3. Full workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`,
   `doc`, `doctest`, `nextest --workspace --profile ci`, `RIZZDB_STORAGE=column`, and
   `scripts/check-bench-plain.py`).
4. Mark `S2` as **Done** in [docs/roadmap.md](../../roadmap.md).

## Outcome

- Shipped the complete `S2` verification suite with zero `unsafe` and zero new dependencies:
  - 4 `.slt` corpus files executed across `Reference`, `Lsm`, and `Column` storage engines.
  - 120 randomized SQL queries verified against `rizzdb-model` across all 3 storage backends
    (reproducible via `RIZZDB_SEED`).
  - 31 cross-engine SQL queries verified byte-for-byte against SQLite 3.45 (with
    `PRAGMA case_sensitive_like = ON`).
- Local checks passed: `cargo fmt --all --check`, both `cargo clippy` commands (`-D warnings`),
  `cargo xtask check-disallowed`, `cargo doc --workspace --no-deps`, `cargo test --doc`,
  `RIZZDB_STORAGE=column`, `scripts/check-bench-plain.py`, and
  `cargo nextest run --workspace --profile ci` (1451/1452 + pre-existing timing-sensitive
  `a_failed_validation_is_validate_time_in_the_anatomy` re-verified in isolation). Local checks
  only; hosted CI not yet observed.
