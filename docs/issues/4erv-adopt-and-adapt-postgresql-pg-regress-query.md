---
id: ISS-4erv
title: "Adopt and adapt PostgreSQL pg_regress query suites and pg_isolation concurrent specs"
status: done
priority: P1
milestone: MS-0027
depends: [ISS-2e9h]
created: 2026-12-12
closed: 2026-12-12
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

## Outcome

- Added `-- @include` fixture support to `scripts/pg_regress_runner.py` (ignoring `_*.sql` helper
  files in standalone discovery) and created the shared adapted `test_setup` fixture
  (`tests/pg_regress/_test_setup.sql` + `_test_teardown.sql` with `int2_tbl`, `int4_tbl`,
  `int8_tbl`, `float8_tbl`, `text_tbl`, `char_tbl`, `varchar_tbl`, and a deterministic `onek`
  table) runnable across both `row` and `column` layouts.
- Adopted and adapted all 9 PostgreSQL query-execution suites under `tests/pg_regress/`:
  `select.sql`, `select_distinct.sql`, `select_having.sql`, `limit.sql`, `aggregates.sql`,
  `join.sql`, `subselect.sql`, `union.sql`, and `with.sql`, with every omitted `MS-0023` or
  non-goal section tagged via machine-checked `-- @skip[planned:ISS-XXXX]` / `-- @skip[non-goal:*]`.
- Fixed the in-scope planner/executor discrepancy uncovered by `join.sql` (`INNER JOIN ... ON`
  residual arithmetic/function expressions such as `b.unique1 = a.unique1 + 4`) by splitting
  complex `INNER JOIN` `ON` conjuncts into `expr_eval`'s post-filter across both scan and
  grouped-aggregate paths (`crates/rizzdb-query/src/sql/expr_eval.rs`), with Rust regression test
  `inner_join_complex_on_expression_compat` covering `row` and `column` storage.
- Built the `isolationtester`-style multi-session permutation runner in
  `scripts/pg_isolation_runner.py` (supporting `setup`, `teardown`, named `session`/`step` blocks,
  `permutation` interleavings, `# @pg_compare` live PG 16 `REPEATABLE READ` differential checks,
  `# @expect` SQLSTATE/outcome assertions, `# @verify` independent-connection committed-state checks,
  and machine-checked `# @skip[...]` tags) and wired it into `scripts/verify-pg-compat.py`.
- Adopted and adapted 7 Snapshot-Isolation-relevant PostgreSQL isolation specs under
  `tests/pg_isolation/`: `fk-concurrent-pk-upd.spec`, `fk-snapshot.spec`,
  `fk-fastpath-null-key.spec`, `insert-conflict-do-nothing.spec`, `insert-conflict-do-update.spec`,
  `delete-abort-savept.spec`, and `horizons.spec`, explicitly documenting why `READ COMMITTED` /
  pessimistic row-lock specs (`eval-plan-qual*`, `deadlock-*`, `lock-*`, `tuplelock-*`) are
  excluded under `ADR-0005`.
- Verified with `scripts/check-scripts.py` (51 Python files + 20 test suites including
  `PgIsolationRunnerTest` + shellcheck), `scripts/check-closeout.py --fast` (1,464/1,464 passed),
  and live `scripts/verify-pg-compat.py --expect-pg-major 16` (**2,911 passed, 0 failed**: 2,604
  `pg-regress` across 31 files, 180 `tlp-4way`, 92 `isolation` across 7 `.spec` files, 35 `pgwire`).

