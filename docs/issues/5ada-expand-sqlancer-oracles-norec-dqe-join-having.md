---
id: ISS-5ada
title: "Expand SQLancer oracles (NoREC, DQE, JOIN/HAVING/DISTINCT TLP) and add pgwire SQLsmith-style AST fuzzer"
status: done
priority: P1
milestone: MS-0027
depends: [ISS-xeye]
created: 2026-12-12
closed: 2026-12-12
---

# ISS-5ada — Expand SQLancer oracles (NoREC, DQE, JOIN/HAVING/DISTINCT TLP) and add pgwire SQLsmith-style AST fuzzer

## Goal

Our current `tlp-4way` oracle in `scripts/verify-pg-compat.py` exercises only 60 single-table
`SELECT` predicates drawn from 30 fixed atoms, leaving `UPDATE`/`DELETE` predicate evaluation,
multi-table joins, `HAVING`/`DISTINCT`/`GROUP BY` partitioning, index/zone-map pushdown
equivalences, and deeply nested AST combinations lightly probed against PostgreSQL 16.

Significantly deepen generative correctness testing with four proven database-testing oracles:

1. **NoREC (Non-optimizing Reference Engine Construction):**
   - Compare optimized `SELECT COUNT(*) FROM t WHERE P` against unoptimized
     `SELECT COALESCE(SUM(CASE WHEN P THEN 1 ELSE 0 END), 0) FROM t` across `row` plain, `row`
     indexed (`ORDERED`, `BITMAP`, `JSON BITMAP`), `column` indexed (with zone maps), and
     PostgreSQL 16.
2. **DQE (Differential Query Execution for `UPDATE` and `DELETE`):**
   - For randomized predicates `P` (including `NULL`s, `DECIMAL`, `LIKE`/`ILIKE`, `IN`/`NOT IN`,
     `IS DISTINCT FROM`, indexed and non-indexed columns), verify that `UPDATE t SET ... WHERE P`
     and `DELETE FROM t WHERE P` modify/remove the exact same row set as `SELECT id FROM t WHERE P`
     and leave final committed tables identical to PostgreSQL 16 across `row` and `column` layouts.
3. **Multi-table `JOIN` + `HAVING` + `DISTINCT` + `GROUP BY` TLP & 4-way differential:**
   - Extend `--seed`-reproducible TLP and 4-way differential (`PG 16` vs. `row`, `row+idx`,
     `column+idx`) to `INNER`/`LEFT` joins across 2–3 tables, `GROUP BY`/`HAVING` predicates,
     `SELECT DISTINCT`, and `ORDER BY ... NULLS FIRST/LAST LIMIT/OFFSET`.
4. **Schema-aware PostgreSQL AST query fuzzer (SQLsmith-style) over `pgwire`:**
   - Add a time-bounded, `--seed`-reproducible AST fuzzer (in Python or Rust, wired into
     `nightly.yml`) that introspects live tables/columns (including `pg_catalog`), generates random
     syntactically and type-valid nested PostgreSQL queries (`SELECT`, `JOIN`, `CTE`, subqueries,
     `CASE`, casts, aggregates, `ORDER BY`, `LIMIT`), and enforces: zero server panics/crashes,
     bounded memory/timeout enforcement, clean `SQLSTATE` on expected runtime errors (e.g. `22012`,
     `22003`), and differential result agreement with PostgreSQL 16 on deterministic queries.

Fix any engine, planner, index-pushdown, or `pgwire` bugs discovered by these oracles and add
minimal deterministic regression tests for each.

## Tests

- Unit tests in `scripts/tests/verify_pg_compat_test.py` for the NoREC, DQE, JOIN-TLP, and AST
  generator determinism (`--seed` reproducibility).
- Rust regression tests for every bug uncovered by the expanded oracles or AST fuzzer.
- Live `scripts/verify-pg-compat.py --expect-pg-major 16` and nightly `pg-compat` / `fuzz-smoke`
  runs passing with 0 failures.

## Outcome

- Implemented four `--seed`-reproducible generative correctness oracles in
  `scripts/sqlancer_oracles.py` and wired them into `scripts/verify-pg-compat.py` (automatically
  run in hosted `nightly.yml` `pg-compat`):
  1. **NoREC (`run_norec_oracle`)**: compares optimized `COUNT(*) WHERE P` against unoptimized
     `COALESCE(SUM(CASE WHEN P THEN 1 ELSE 0 END), 0)` across PG 16, RizzDB `row` plain, `row`
     indexed (`ORDERED`, `BITMAP`, `JSON BITMAP`), and `column` indexed (with zone maps).
  2. **DQE (`run_dqe_oracle`)**: verifies randomized `UPDATE ... WHERE P` and `DELETE ... WHERE P`
     affect the exact row set returned by `SELECT id FROM t WHERE P` and match PG 16 committed
     state (checked via an independent connection) on indexed `row` and `column` tables.
  3. **Multi-table `JOIN` + `HAVING` + `DISTINCT` TLP & 4-way (`run_join_having_distinct_tlp`)**:
     3-table `INNER`/`LEFT` join TLP, `GROUP BY ... HAVING` TLP, and `SELECT DISTINCT ... ORDER BY
     NULLS FIRST/LAST LIMIT/OFFSET` 4-way differential against PG 16.
  4. **Schema-aware PostgreSQL AST fuzzer (`--suite sqlsmith`, `run_sqlsmith_fuzzer`)**:
     introspects live tables via `information_schema.columns` over `pgwire`, generates nested
     `SELECT`/`JOIN`/`GROUP BY`/`HAVING`/`WITH`/subquery/`CASE`/`ORDER BY`/`LIMIT` queries, and
     enforces zero crashes, `SQLSTATE` parity (`22012`, `22003`, `21000`), and exact differential
     result agreement with PG 16 across `row` and `column` layouts.
- Fixed two real engine bugs uncovered immediately by the `sqlsmith` AST fuzzer:
  1. `crates/rizzdb-sql/src/binder.rs`: `ORDER BY` referencing a column projected multiple times
     (`SELECT t0.id, t0.id FROM t t0 ORDER BY t0.id`) erroneously returned `ambiguous ORDER BY
     column` instead of recognizing all matches point to the same underlying column.
  2. `crates/rizzdb-query/src/exec.rs` (`emit`): identity-ordered projections assumed `positions`
     had no duplicates and moved the column on its first occurrence via `std::mem::replace(...,
     Column::empty(...))`, causing `ResultBatch::new` to **panic** on `SELECT a, a` over an
     already-sorted scan. Fixed by tracking remaining column uses (zero-copy move on last use,
     clone on earlier uses).
- Added deterministic unit tests (`SqlancerOraclesTest` in `scripts/tests/verify_pg_compat_test.py`)
  and Rust regression test `order_by_duplicate_projected_column_not_ambiguous` in
  `crates/rizzdb-query/tests/fast/sql/expressions_cte.rs` covering both bugs across `row` and
  `column` storage.
- Verified with `scripts/check-scripts.py` (52 Python files + 20 test suites + shellcheck),
  `scripts/check-closeout.py --fast` (1,465/1,465 passed), 400 SQLsmith queries across 2 seeds
  (400/400 passed), and live `scripts/verify-pg-compat.py --expect-pg-major 16` (**3,141 passed,
  0 failed** across all 5 suites).

