---
id: ISS-3ect
title: "Add repeatable PostgreSQL 16 differential, TLP/4-way, and isolation verification suite"
status: done
priority: P1
milestone: MS-0026
depends: [ISS-7yc5, ISS-6y3w, ISS-taen, ISS-epex, ISS-xymt, ISS-yebh, ISS-0n52, ISS-mstp, ISS-yt0r, ISS-dkt4]
created: 2026-12-11
closed: 2026-12-12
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

## Behavior

- **New repeatable live PostgreSQL 16 compatibility suite (`scripts/verify-pg-compat.py`):**
  - Launches an isolated temporary PostgreSQL 16 instance (`initdb --no-sync` + `postgres -F` on a free loopback port, cleanly shut down via `SIGINT` fast shutdown) alongside `rizzdb-server` (`--server-bin`, default `target/debug/rizzdb-server` or `target/release/rizzdb-server`).
  - CLI options: `--server-bin PATH`, `--pg-bin DIR` (auto-discovers `/usr/lib/postgresql/*/bin` or `PATH`), `--suite {pg-regress,tlp-4way,isolation,pgwire}` (repeatable, default all 4), `--seed INT` (default `20261211`), `--tlp-queries INT` (default `60`), `--json PATH` (optional summary output).
  - Four suites enforcing **0 failures** (non-zero exit on any failure):
    1. **`pg-regress`:** curated PostgreSQL 16 differential across scalar types (`numeric` up to 38 digits, `int8`, `float8`, `3vl`/`IS [NOT] DISTINCT FROM`, `strings`/`regex` including `2201B` invalid patterns, `LTRIM`/`RTRIM`/`BTRIM`/`POSITION`, `date`/`timestamp`, `json` objects + signed integer array indexing), plus both `row` and `column` tables (`CHECK`, `UNIQUE`, `DEFAULT`, `FOREIGN KEY`, `TRUNCATE` constraint preservation, `RENAME COLUMN` `CHECK` preservation, `CREATE TABLE ... UNIQUE` atomicity, joins, aggregates, subqueries, `UNION`, CTEs, `LIMIT`/`OFFSET`, `ORDER BY` defaults & `NULLS FIRST`/`LAST`, `ON CONFLICT` including `21000` batch duplicates, `RETURNING`, `COPY FROM STDIN` CSV/text & error atomicity).
    2. **`tlp-4way`:** `--seed`-reproducible SQLancer-style TLP partition invariance (`COUNT(*) == T + F + NULL`) plus exact 4-way differential agreement across `PostgreSQL 16`, RizzDB `row` (plain), RizzDB `row` (`ORDERED` + `BITMAP`), and RizzDB `column` (`ORDERED` + `BITMAP`) including `ORDER BY` defaults, `NULLS FIRST`/`LAST`, `GROUP BY`, and `LIMIT`.
    3. **`isolation`:** Hermitage Snapshot Isolation (`G1a`, `G1b`, `P4` Lost Update with `40001`, `G-single`), concurrent parent `DELETE` vs. child `INSERT` (`RESTRICT`, `CASCADE`, `SET NULL` on `row` and `column` preventing dangling FKs), concurrent `UNIQUE` secondary-index inserts on `row` and `column`, concurrent `ON CONFLICT`, and `SAVEPOINT` rollback after error.
    4. **`pgwire`:** `25P02` aborted-transaction rollback semantics, multi-column `binary=True` round-trip across all 10+ SQL types (including narrow and 38-digit `NUMERIC`, `NULL`), `psycopg` v3 pipelining, and exact `SQLSTATE` parity vs. PostgreSQL 16 (`22012`, `22003`, `2201B`, `21000`, `22023`, `22P02`, `23502`, `23503`, `23505`, `23514`, `42601`, `42P01`, `42703`, `42P07`).
- **Nightly CI integration (`.github/workflows/nightly.yml`):**
  - Add `pg-compat` job on `ubuntu-latest` installing `postgresql-16` (or using preinstalled PG 16) + `psycopg[binary]`, building `rizzdb-server`, and running `python3 scripts/verify-pg-compat.py --server-bin target/debug/rizzdb-server`.
- **Documentation (`docs/testing.md`, `docs/postgresql-compatibility.md`):**
  - Document `scripts/verify-pg-compat.py` in `docs/testing.md` and `docs/postgresql-compatibility.md`.

## Tests

- Fast in-process unit tests in `scripts/tests/verify_pg_compat_test.py` testing CLI parsing, value/row normalization (`Decimal`, `float`, `JSON`, `Date`, `Timestamp`, `bytes`, `NULL`), `find_pg_bin` discovery, SQLite/PG result diffing helpers, and summary exit-code logic (`< 0.5 s`, no external PG required).
- `scripts/check-scripts.py` (`ruff`, `py_compile`, and all `scripts/tests/*_test.py`).
- Live end-to-end execution of `python3 scripts/verify-pg-compat.py --server-bin target/debug/rizzdb-server` against local PostgreSQL 16 passing all 4 suites with **0 failures**.
- Hosted `.github/workflows/nightly.yml` run verifying the new `pg-compat` job passes cleanly on GitHub Actions.

## Outcome

- Added [`scripts/verify-pg-compat.py`](scripts/verify-pg-compat.py) launching an isolated temporary PostgreSQL 16 instance (`initdb --no-sync` + `postgres -F`, fast `SIGINT` shutdown) alongside `rizzdb-server` across four suites enforcing 0 failures:
  - `pg-regress` (144 checks): curated scalar, `row` and `column` table, DDL (`TRUNCATE`/`RENAME COLUMN`/`CREATE TABLE ... UNIQUE`), join, aggregate, subquery, `UNION`, CTE, `ORDER BY` defaults & `NULLS FIRST`/`LAST`, `ON CONFLICT`, `RETURNING`, and `COPY FROM STDIN` differential against PostgreSQL 16.
  - `tlp-4way` (180 checks): `--seed`-reproducible SQLancer TLP partition invariance (`T + F + NULL = all`) + 4-way differential (`PostgreSQL 16` vs. `row` plain vs. `row` indexed vs. `column` indexed).
  - `isolation` (20 checks): Hermitage Snapshot Isolation (`G1a`, `G1b`, `P4` with `40001`, `G-single`), concurrent parent `DELETE` vs. child `INSERT` across `RESTRICT`/`CASCADE`/`SET NULL` and `row`/`column`, concurrent `UNIQUE` secondary-index inserts, concurrent `ON CONFLICT`, and `SAVEPOINT` rollback after error.
  - `pgwire` (17 checks): `25P02` aborted-transaction rollback semantics, 12-column `binary=True` round-trip across all supported SQL types (including narrow and 38-digit `NUMERIC` and `NULL`), `psycopg` v3 pipelining, and exact `SQLSTATE` parity vs. PostgreSQL 16 (which immediately caught and fixed invalid-text `CAST(... AS INT|FLOAT)` returning `42601` instead of `22P02` in `crates/rizzdb-query/src/sql/expr_eval.rs`).
- Added fast in-process unit tests in [`scripts/tests/verify_pg_compat_test.py`](scripts/tests/verify_pg_compat_test.py), wired the `pg-compat` job into [`.github/workflows/nightly.yml`](.github/workflows/nightly.yml), and documented the suite in [`docs/testing.md`](docs/testing.md) and [`docs/postgresql-compatibility.md`](docs/postgresql-compatibility.md).
- Verified with `scripts/check-scripts.py` (ruff, `py_compile`, `shellcheck`, all 20 script unit tests), `scripts/check-closeout.py --fast` (1,451 / 1,451 CI nextest tests), and live `python3 scripts/verify-pg-compat.py --server-bin target/debug/rizzdb-server` (**361 passed, 0 failed** in 7.4 s against PostgreSQL 16.16).


