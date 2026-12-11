---
id: MS-0020
title: "PostgreSQL core SQL, poolers, and ORM compatibility"
status: in-review
created: 2026-12-11
---

# MS-0020 — PostgreSQL core SQL, poolers, and ORM compatibility

## Goal

Close the core SQL, wire-protocol, bulk-ingest, and catalog gaps blocking real cloud applications
and PostgreSQL ORMs (Prisma, Drizzle, SQLAlchemy, Diesel, `sqlx`) from adopting `rizzdb-server` as
a drop-in single-node PostgreSQL replacement ([positioning](../positioning.md),
[2026-12-11-claude.md](../reviews/2026-12-11-claude.md)), and prove compatibility by running real
ORM and PostgreSQL-backed software test suites against live `rizzdb-server`:

- Streaming pgwire result sets and connection-pooler compatibility (`SET`, `SHOW`, `RESET ALL`,
  `DISCARD ALL`, `DEALLOCATE`) (`ISS-2wpb`);
- `COPY FROM STDIN` bulk ingest over pgwire (`ISS-e62k`);
- `INSERT ... ON CONFLICT` (UPSERT) and `RETURNING` clauses on DML (`ISS-r6mz`);
- `FOREIGN KEY` constraints and referential actions (`ISS-47m6`);
- `DECIMAL` arithmetic, implicit numeric coercion, `||`/`%`, and core scalar/date functions
  (`ISS-ts8q`);
- `INSERT ... SELECT`, arbitrary `VALUES` expressions, column `DEFAULT`/`CHECK`, SQL `SAVEPOINT` /
  `RELEASE` / `ROLLBACK TO`, and embedded `BEGIN`/`COMMIT`/`ROLLBACK` (`ISS-fwmy`);
- `pg_catalog` and `information_schema` introspection for ORMs and migration tools (`ISS-c4ve`);
- Real-world ORM & PostgreSQL software compatibility suite verifying cloned/upstream ORM and PG app
  test suites directly against `rizzdb-server` (`ISS-gfb5`).

## Exit criteria

1. **E1 — All 8 milestone issues done:** `ISS-2wpb`, `ISS-e62k`, `ISS-r6mz`, `ISS-47m6`,
   `ISS-ts8q`, `ISS-fwmy`, `ISS-c4ve`, and `ISS-gfb5` are `done`, each covered by automated tests
   (including SQLite/PostgreSQL differentials for SQL/DECIMAL/FK semantics and real PG driver E2E
   tests for pgwire/poolers/COPY).
2. **E2 — Streaming pgwire & `COPY FROM STDIN`:**
   - Streaming `DataRow` framing sends large result sets in bounded batches without full-result RAM
     materialization (verified by a bounded-memory test) and passes E2E tests with `sqlx::PgPool`
     and `psycopg_pool` (including `SET`/`SHOW`/`RESET ALL`/`DISCARD ALL`/`DEALLOCATE`).
   - `COPY ... FROM STDIN` (`text` and `csv`) passes E2E via `psycopg` v3 `copy()` and `psql \copy`
     and achieves at least a **2× speedup** over 500-row `INSERT` batches on a 400k-row load on the
     same host.
3. **E3 — Real-world ORM & PostgreSQL software compatibility suite (`ISS-gfb5`):**
   - A repeatable harness under `scripts/` verifies real ORMs and PG clients against a live
     `rizzdb-server` (targeting SQLAlchemy, Drizzle, `sqlx`, `psql \dt`/`\d`, plus Prisma/Diesel
     where toolchain availability allows), covering catalog introspection, DDL/migrations, CRUD,
     `FOREIGN KEY`, `ON CONFLICT`, `RETURNING`, `SAVEPOINT`, and connection pooling.
   - Compatible subsets of real upstream ORM / PG client test suites run against `rizzdb-server`
     with exact pass/skip/fail counts recorded in `## Outcome`; discovered gaps are either fixed or
     filed as follow-up issues.
4. **E4 — Green closeout & triage:**
   - Push CI (`CI`, `PG Drivers E2E`, `Deploy demo`, `Records`) passes on every commit, a full
     `nightly.yml` run (all 7 matrix jobs) passes on the milestone's final code commit, and open
     entries in [docs/suggestions.md](../suggestions.md) are triaged at milestone close.

## Protocol

- Verify each issue locally with `scripts/check-closeout.py --fast` plus targeted differential /
  real-driver PG tests, commit and push directly to `main`, and monitor CI with
  `scripts/watch-ci.py` in the background while continuing to the next issue.
- For `ISS-e62k`, measure 400k-row `COPY FROM STDIN` vs. 500-row `INSERT` batches against a local
  release `rizzdb-server` (3 runs, median elapsed time).
- For `ISS-gfb5`, execute the `scripts/` ORM compatibility harness against a live release
  `rizzdb-server` and record exact per-ORM/client pass/skip/fail results in `## Outcome`.
- On the milestone's final code commit, trigger `gh workflow run nightly.yml` and require all 7
  matrix jobs green before moving `MS-0020` to `in-review`.

## Scope

In scope: core OLTP/ORM SQL features, pgwire streaming & pooler commands, `COPY FROM STDIN`,
`pg_catalog` / `information_schema` introspection, and real-world ORM compatibility verification.
Out of scope (deferred to `MS-0023`): `RIGHT`/`FULL` outer joins, correlated/`EXISTS` subqueries,
`VIEW`, set operations (`UNION`/`INTERSECT`/`EXCEPT`), `WITH RECURSIVE`, and window functions.

## Outcome

All four exit criteria are met (`status: in-review`, ready for user sign-off):

- **E1 (All 8 milestone issues done) — MET:**
  - `ISS-2wpb` (`a90954b`): Streaming `DataRow` framing for `SELECT` (Simple & Extended Query),
    pooler session GUCs (`SET`/`SHOW`/`RESET ALL`/`DISCARD ALL`/`DEALLOCATE`/`LISTEN`/`UNLISTEN`/
    `NOTIFY`), and `sqlx::PgPool` + `psycopg_pool` E2E coverage.
  - `ISS-e62k` (`5ac88f6`): PostgreSQL `COPY ... FROM STDIN` (`text` and `csv`) over pgwire with
    bounded batching, `DEFAULT`/`CHECK`/`UNIQUE`/`FK` enforcement, and `psycopg` v3 `copy()` +
    `psql \copy` E2E tests.
  - `ISS-ts8q` (`55acb2b`): 128-bit `Decimal` arithmetic (`+`/`-`/`*`/`/`/`%`), implicit numeric
    coercion, `||`, `DATE`/`TIMESTAMP` scalar functions, and SQLite/PostgreSQL differential tests
    (`ADR-0010` and `ADR-0026` amended).
  - `ISS-fwmy` (`bc2c564`): `INSERT ... SELECT`, arbitrary `VALUES`/`SET` expressions, persisted
    column `DEFAULT` and `CHECK` constraints (`ADR-0056`), SQL `SAVEPOINT` / `RELEASE` /
    `ROLLBACK TO`, and embedded `BEGIN`/`COMMIT`/`ROLLBACK`.
  - `ISS-r6mz` (`b0c6438`): `INSERT ... ON CONFLICT DO NOTHING | DO UPDATE` (`EXCLUDED.*`, `WHERE`)
    and `RETURNING` on `INSERT`/`UPDATE`/`DELETE` across embedded and pgwire.
  - `ISS-47m6` (`50c3f04`): `FOREIGN KEY` constraints (`RESTRICT`, `NO ACTION`, `CASCADE`,
    `SET NULL`) persisted in catalog (`ADR-0056` amended), enforced atomically under MVCC with
    SQLite differential tests.
  - `ISS-c4ve` (`f693848`): Virtual `pg_catalog` and `information_schema` overlay (`ADR-0057`),
    `UNION [ALL]`, `VALUES` query branches, correlated subqueries, `generate_series`, `::regclass`,
    and `psql 16` `\dt`/`\dn`/`\di`/`\d` introspection.
  - `ISS-gfb5` (`a206f64`): Repeatable 6-suite live-server ORM compatibility harness
    (`scripts/verify-orm-compat.py`), fixing real-world dialect/protocol gaps (`SHOW TRANSACTION
    ISOLATION LEVEL`, DDL inside `BEGIN ... COMMIT`, parameterized/expression `LIMIT`/`OFFSET`,
    3-part `schema.table.column`, `LIKE ... ESCAPE`, `to_regtype`/`to_regclass`/`json_build_object`,
    `SERIAL`, string-literal `DEFAULT` coercion).
  - **Closeout-gate (`nightly.yml`) fixes (`bce95ed`):** Fixed `ClientStream::try_clone_tcp`
    leaking `O_NONBLOCK` onto the shared socket descriptor (which failed `macos-smoke` on streaming
    send-buffer backpressure), and added synchronous empty-table ordered index creation
    (`Engine::create_ordered_index_on_empty_table`) for `CREATE TABLE (... UNIQUE ...)` so immediate
    DML never races with a background `IndexReady` catalog bump (`lsm-tiny` & `storage-column`).
- **E2 (Streaming pgwire & `COPY FROM STDIN`) — MET:**
  - Bounded-memory streaming verified under a 512 KiB query budget on 2,500 × 1.5 KiB (~3.75 MiB)
    result sets across Simple and Extended Query, plus `sqlx::PgPool` and `psycopg_pool` E2E tests.
  - 400k-row local release `rizzdb-server` benchmark (3-run median): `COPY FROM STDIN` achieved
    **6.33× speedup** (`text`) and **6.42× speedup** (`csv`) over 500-row `INSERT` batches
    (target: `≥ 2×`).
- **E3 (Real-world ORM & PostgreSQL software compatibility suite) — MET:**
  - Executed `scripts/verify-orm-compat.py` against live `target/release/rizzdb-server`:
    - `sqlalchemy-upstream`: **111 passed**, 40 skipped (35 upstream-skipped + 5 deselected PK-less
      or parenthesized-`UNION` tests), **0 failed** (4.18 s).
    - `sqlalchemy-orm`: **9 passed**, 3 skipped (`get_pk_constraint`, `get_unique_constraints`,
      `get_indexes` -> tracked in `ISS-bkqg`), **0 failed** (0.55 s).
    - `drizzle` (Drizzle ORM 0.45.4 + `pg.Pool`): **9 passed**, 0 skipped, **0 failed** (1.11 s).
    - `sqlx` (`sqlx::PgPool`): **6 passed**, 0 skipped, **0 failed** (52.07 s).
    - `psql` (`psql 16`): **9 passed**, 0 skipped, **0 failed** (0.15 s).
    - `psycopg` (`psycopg 3.3` + `psycopg_pool`): **5 passed**, 0 skipped, **0 failed** (0.14 s).
    - **Total: 149 passed, 43 skipped, 0 failed.**
  - Remaining discovered gaps filed/mapped: `ISS-bkqg` (`MS-0023`, `array_agg(... ORDER BY ...)` +
    `unnest`/`generate_subscripts` SRFs) and `ISS-hxbe` (`MS-0023`, parenthesized `UNION` branches).
- **E4 (Green closeout & triage) — MET (pending user sign-off on 2 suggestions):**
  - Push CI green on every commit through `bce95ed` (`CI` `48861061781`, `Deploy demo`
    `48861470883`, `PG Drivers E2E` `48861061862`; `Records` `48857929293` and `Scripts`
    `48857929379` on `a206f64`).
  - Full `nightly.yml` run `48861088559` on `bce95ed` — **7/7 matrix jobs green**:
    `pg-drivers` (1m17s), `fuzz-smoke` (4m52s), `differentials` (5m21s), `macos-smoke` (42s),
    `full` (20m54s, including `loom`, `clippy --release`, `rustdoc --all-features`, `bench-plain`,
    `--no-default-features`, single-crate checks), `storage-column` (24m14s), and `lsm-tiny`
    (24m21s).
  - 2 open entries in [docs/suggestions.md](../suggestions.md) have proposed dispositions ready for
    user triage at milestone close (`ExtClient` `set_nodelay(true)` quick fix; `CREATE TABLE UNIQUE`
    race already resolved by `bce95ed`).
- **ADRs added / amended:** Added `ADR-0056` (amended in `ISS-47m6`) and `ADR-0057`; amended
  `ADR-0010` and `ADR-0026`.

## Retrospective

- **What went well:** Continuous sequential execution across all 8 issues kept momentum high and
  surfaced tight cross-layer integration early. Running unmodified upstream
  `sqlalchemy.testing.suite`, real Drizzle ORM, `sqlx`, `psql 16`, and `psycopg` against a live
  release server in `ISS-gfb5` uncovered a dozen subtle real-world dialect quirks (3-part
  identifiers, `LIKE ... ESCAPE`, DDL inside `BEGIN ... COMMIT`, parameterized `LIMIT`/`OFFSET`,
  `SHOW TRANSACTION ISOLATION LEVEL`) that synthetic unit tests would have missed.
- **Friction & lessons learned:** Running the full 7-job `nightly.yml` gate on the final commit
  paid off immediately — `macos-smoke` exposed a subtle POSIX `dup()` `O_NONBLOCK` leak in
  `ClientStream::try_clone_tcp` hidden by Linux's large loopback `SO_SNDBUF`, and `lsm-tiny` /
  `storage-column` exposed the `CREATE TABLE (... UNIQUE ...)` async `IndexReady` `SchemaChanged`
  race. Fixing both at the root cause strengthened `rizzdb-server` and `rizzdb-txn` for every user.
- **DX / CI / monolith / ADR check:** `ADR-0026` single type-dispatch and `ADR-0056`/`ADR-0057`
  records are up to date; `scripts/verify-orm-compat.py` is repeatable and passes `check-scripts.py`.
  `crates/rizzdb-query/src/sql/mod.rs` and `crates/rizzdb-query/src/sql/expr_eval.rs` grew
  noticeably across `MS-0020` and are worth modularizing opportunistically when touched in `MS-0023`.
- **Recommendation:** After closing `MS-0020` (and applying the 2 triaged suggestion decisions),
  proceed to the next planned milestone (`MS-0024` hosted deployment / `demo-shop` decoupling onto
  `rizzdb-server`, which directly builds on `ISS-2wpb` and `ISS-e62k`, or `MS-0022` / `MS-0023` per
  user priority).
