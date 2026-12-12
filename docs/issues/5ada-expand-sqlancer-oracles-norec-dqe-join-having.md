---
id: ISS-5ada
title: "Expand SQLancer oracles (NoREC, DQE, JOIN/HAVING/DISTINCT TLP) and add pgwire SQLsmith-style AST fuzzer"
status: planned
priority: P1
milestone: MS-0027
depends: [ISS-xeye]
created: 2026-12-12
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
