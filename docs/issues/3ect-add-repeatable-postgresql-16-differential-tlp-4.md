---
id: ISS-3ect
title: "Add repeatable PostgreSQL 16 differential, TLP/4-way, and isolation verification suite"
status: planned
priority: P1
milestone: MS-0026
depends: [ISS-7yc5, ISS-6y3w, ISS-taen, ISS-epex, ISS-xymt, ISS-yebh, ISS-0n52, ISS-mstp, ISS-yt0r, ISS-dkt4]
created: 2026-12-11
---

# ISS-3ect — Add repeatable PostgreSQL 16 differential, TLP/4-way, and isolation verification suite

## Goal

A 20-second ad-hoc experiment comparing live PostgreSQL 16 against `rizzdb-server` over `pgwire`
independently uncovered three P0 correctness/data-safety defects (`ISS-7yc5` concurrent dangling
foreign keys, `ISS-6y3w` inexact decimal literals/predicates, `ISS-taen` `ON CONFLICT` batch
duplicate updates) plus four additional SQL and wire-protocol defects (`ISS-0n52`, `ISS-mstp`,
`ISS-yt0r`, `ISS-dkt4`) that had all slipped past our existing SQLite differential oracle
(`crates/rizzdb-query/tests/diff/sql_oracle.rs`) and ORM smoke harness
(`scripts/verify-orm-compat.py`). Alongside Astra's schema-integrity P0s (`ISS-epex`, `ISS-xymt`,
`ISS-yebh`), all of these belong under one live PostgreSQL 16 regression gate.

To prevent regressions and continuously verify new SQL/storage features (including upcoming
`MS-0023` views, outer joins, set operations, and window functions) against real PostgreSQL
semantics, add a permanent, repeatable PostgreSQL 16 verification suite:

1. **New script `scripts/verify-pg-compat.py`** (with unit tests in `scripts/tests/` and clean
   `scripts/check-scripts.py` compliance) that launches an isolated local PostgreSQL 16 instance
   (`initdb`/`postgres` on a temp dir & free loopback port) alongside `rizzdb-server` and runs four
   suites:
   - **Curated `pg_regress`-style differential** across both `row` and `column` tables: `numeric`
     (including `p > 18`), `int8`/`float8`, 3VL/`boolean`/`IS DISTINCT FROM`, `strings`/`regex`,
     `date`/`timestamp`, `json` (objects + integer array indexing), `join`, `aggregates`,
     `subselect`, `union`, `with`, `limit`, `order by` (`NULLS FIRST/LAST` + default NULL order),
     `insert_conflict`, `returning`, `foreign_key`, `constraints`, `TRUNCATE`/`RENAME COLUMN`/
     `CREATE TABLE ... UNIQUE` DDL constraint preservation, `transactions` (`SAVEPOINT`), and
     `copy2` (`COPY FROM STDIN` text/CSV edge cases & error atomicity).
   - **SQLancer-style metamorphic TLP + 4-way differential oracle** (`--seed` reproducible):
     randomized predicates and queries checked for TLP partition invariance (`T + F + NULL = all`)
     and exact 4-way agreement across `PostgreSQL 16`, RizzDB `row` (plain), RizzDB `row`
     (`ORDERED` + `BITMAP`), and RizzDB `column` (`ORDERED` + `BITMAP`).
   - **Hermitage (Snapshot Isolation) + PG `isolationtester`-style concurrency over `pgwire`:**
     `G1a`, `G1b`, `P4` (Lost Update + `40001`), `G-single`, concurrent parent `DELETE` vs. child
     `INSERT` (`RESTRICT`/`CASCADE`/`SET NULL`), concurrent `UNIQUE` secondary-index inserts on
     `row` and `column`, concurrent `ON CONFLICT`, and `SAVEPOINT` rollback after error.
   - **`pgwire` protocol parity:** `25P02` aborted-transaction semantics, multi-column `binary=True`
     round-trip across all supported SQL types (including `NUMERIC`), `psycopg` pipelining, and
     `SQLSTATE` parity vs. PostgreSQL 16.
2. **Nightly CI integration:** run `scripts/verify-pg-compat.py` in `.github/workflows/nightly.yml`
   (alongside `pg-drivers`) so every nightly matrix enforces 0 failures against live PostgreSQL 16.
3. **Documentation:** reference the suite in `docs/testing.md` and `docs/postgresql-compatibility.md`.

When this issue closes, `scripts/verify-pg-compat.py` passes with 0 failures locally and in a
hosted `nightly.yml` run, and `scripts/check-scripts.py` is green.
