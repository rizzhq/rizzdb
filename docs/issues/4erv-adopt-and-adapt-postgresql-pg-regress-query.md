---
id: ISS-4erv
title: "Adopt and adapt PostgreSQL pg_regress query suites and pg_isolation concurrent specs"
status: planned
priority: P1
milestone: MS-0027
depends: [ISS-2e9h]
created: 2026-12-12
---

# ISS-4erv — Adopt and adapt PostgreSQL pg_regress query suites and pg_isolation concurrent specs

## Goal

Extend the live PostgreSQL 16 differential runner from `ISS-2e9h` to cover PostgreSQL's core
query-execution regression suites and concurrent `isolationtester` specifications from
`refs/postgres/src/test/`:

1. **Adapted `pg_regress` query suites (`refs/postgres/src/test/regress/sql/`):**
   - Provide a clean adapted subset of `test_setup.sql` fixtures (`int2_tbl`, `int4_tbl`,
     `int8_tbl`, `float8_tbl`, `text_tbl`, `char_tbl`, `varchar_tbl`, and a deterministic `onek`
     fixture) runnable on both `row` and `column` layouts.
   - Adopt and adapt `select.sql`, `select_distinct.sql`, `select_having.sql`, `limit.sql`,
     `aggregates.sql`, `join.sql` (supported `INNER`/`LEFT`/`CROSS` joins), `subselect.sql`,
     `union.sql` (supported `UNION [ALL]`), and `with.sql` (non-recursive CTEs).
   - Tag every omitted `MS-0023` or non-goal section with `-- @skip[planned:ISS-XXXX]` (`RIGHT`/
     `FULL` joins, `INTERSECT`/`EXCEPT`, `WITH RECURSIVE`, `VIEW`, `WINDOW`, `ARRAY`) or
     `-- @skip[non-goal:<reason>]` (`DECLARE CURSOR`, `FETCH BACKWARD`, `PL/pgSQL`, `RULES`,
     `EXPLAIN`, custom aggregates), and **fix every in-scope SQL/planner/executor discrepancy**
     found against PostgreSQL 16 across `row` and `column` storage.
2. **Adapted `pg_isolation` concurrent specs (`refs/postgres/src/test/isolation/specs/`):**
   - Add a lightweight `isolationtester`-style multi-session permutation runner to
     `scripts/verify-pg-compat.py` (supporting `setup`, `teardown`, named `session` steps, and
     explicit `permutation` interleavings with independent-connection post-commit verification).
   - Adopt and adapt Snapshot-Isolation-relevant specs covering foreign keys, upserts, savepoints,
     and visibility horizons: `fk-concurrent-pk-upd.spec`, `fk-snapshot*.spec`,
     `fk-fastpath-null-key.spec`, `insert-conflict-do-nothing*.spec`,
     `insert-conflict-do-update*.spec`, `delete-abort-savept*.spec`, and `horizons.spec`.
   - Maintain a skip manifest explicitly documenting why `READ COMMITTED` / row-lock-only specs
     (`eval-plan-qual*`, `deadlock-*`, `lock-*`) are excluded under RizzDB's optimistic Snapshot
     Isolation model.

## Tests

- Unit tests in `scripts/tests/verify_pg_compat_test.py` for the `pg_isolation` `.spec` parser and
  permutation execution engine.
- Rust regression tests (`crates/rizzdb-query`, `crates/rizzdb-txn`, `crates/rizzdb-server`) for
  every SQL/planner/MVCC defect uncovered by the adapted suites.
- Live `scripts/verify-pg-compat.py --expect-pg-major 16` passing with 0 failures across all
  adopted `pg_regress` query suites and `pg_isolation` permutations on both `row` and `column`
  tables.
