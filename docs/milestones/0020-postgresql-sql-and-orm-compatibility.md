---
id: MS-0020
title: "PostgreSQL core SQL, poolers, and ORM compatibility"
status: active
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
