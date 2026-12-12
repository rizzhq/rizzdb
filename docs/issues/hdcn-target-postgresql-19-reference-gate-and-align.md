---
id: ISS-hdcn
title: "Target PostgreSQL 19 reference gate and align advertised server_version and pg_catalog"
status: done
priority: P2
depends: []
created: 2026-12-12
adrs: [ADR-0056]
closed: 2026-12-12
---

# ISS-hdcn — Target PostgreSQL 19 reference gate and align advertised server_version and pg_catalog

## Goal

`MS-0027` pinned the live differential gate to PostgreSQL 16 (running on `ubuntu-24.04` in
`.github/workflows/nightly.yml`) while `rizzdb-server` still advertises
`server_version = "15.0 (RizzDB)"` / `server_version_num = "150000"` in
`crates/rizzdb-server/src/protocol.rs` and `crates/rizzdb-query/src/sql/expr_eval.rs`.
PostgreSQL 19.0 reached GA on 2026-11-19 (supported through 2031).

Move RizzDB's reference target and advertised wire identity directly to **PostgreSQL 19**:

1. **Upgrade the pinned differential reference to PostgreSQL 19:**
   - Update `.github/workflows/nightly.yml` (`pg-compat` and `orm-compat`) to install
     `postgresql-19` and `postgresql-client-19` from the official PGDG apt repository
     (`apt.postgresql.org`) on `ubuntu-latest`, and run `scripts/verify-pg-compat.py` with
     `--pg-bin /usr/lib/postgresql/19/bin --expect-pg-major 19`.
   - Update `docs/postgresql-compatibility.md` and `docs/testing.md` to reference PostgreSQL 19.
   - Re-verify all 32 `tests/pg_regress/*.sql`, 7 `tests/pg_isolation/*.spec`, SQLancer
     TLP/NoREC/DQE/SQLsmith, Hermitage + Elle, and `pgwire` checks against live PostgreSQL 19
     with 0 failures, resolving any PG 16 → PG 19 semantic or SQLSTATE differences.
   - Evaluate high-value PostgreSQL 18/19 SQL additions for RizzDB's subset (e.g., `RETURNING
     OLD`/`NEW`, `INSERT ... ON CONFLICT ... DO SELECT`, and `IGNORE NULLS` alongside `ISS-tqcm`),
     implementing clean in-scope items or classifying deferred ones in the skip manifest.
2. **Align advertised `server_version` and virtual `pg_catalog`:**
   - Bump `server_version` to `"19.0 (RizzDB)"` and `server_version_num` to `"190000"` across
     `rizzdb-server` startup `ParameterStatus`, `SHOW server_version[_num]`, `current_setting()`,
     and `pg_settings`.
   - Audit and fill any `pg_catalog` columns queried by `psql 19`, SQLAlchemy 2.x `inspect()`,
     Drizzle ORM, and `sqlx` when `server_version_num >= 190000` (e.g., `pg_constraint.conenforced`
     and any PG 16–19 reflection columns) so `verify-orm-compat.py --require-all` passes with 0
     failures against `psql 19`.

## Tests

- `scripts/verify-pg-compat.py --expect-pg-major 19` passes with 0 failures locally and in hosted
  `nightly.yml` (`pg-compat` on `ubuntu-latest` with PGDG `postgresql-19`).
- `scripts/verify-orm-compat.py --require-all` passes with 0 failures with `psql 19`, SQLAlchemy,
  Drizzle, `sqlx`, and `psycopg` when `server_version_num = 190000`.
- Unit tests in `rizzdb-server` and `rizzdb-query` verifying `server_version` /
  `server_version_num` consistency and new `pg_catalog` columns.

## Outcome

- **PostgreSQL 19 SQL-standard `FOREIGN KEY` `RESTRICT` (`23001`) vs. `NO ACTION` (`23503`) (`ADR-0056` amendment):**
  - Running the full live suite against PostgreSQL 19.0 immediately surfaced PG 19's SQL-standard
    distinction between `RESTRICT` (`23001` `restrict_violation`) and `NO ACTION` (`23503`
    `foreign_key_violation`).
  - Added `ForeignKeyAction::NoAction` (additive catalog tag byte `3`, preserving `0 = Restrict`,
    `1 = Cascade`, `2 = SetNull`) in `crates/rizzdb-core/src/schema.rs` and
    `Error::RestrictViolation` (`23001`) in `crates/rizzdb-core/src/error.rs` &
    `crates/rizzdb-server/src/wire.rs`.
  - Updated `crates/rizzdb-sql/src/parser.rs`, `crates/rizzdb-query/src/sql/fk.rs`, and
    `crates/rizzdb-query/src/sql/pg_catalog.rs` so omitted `ON DELETE`/`ON UPDATE` and explicit
    `NO ACTION` emit `NoAction` (`'a'`, `NO ACTION`, `23503`) while explicit `RESTRICT` emits
    `Restrict` (`'r'`, `RESTRICT`, `23001`).
  - Extended `tests/pg_regress/foreign_key.sql` with explicit `NO ACTION` vs. `RESTRICT` SQLSTATE
    checks.
- **PostgreSQL 19 wire identity & `pg_catalog` alignment:**
  - Bumped `server_version` to `"19.0 (RizzDB)"`, `server_version_num` to `"190000"`, and
    `VERSION()` to `"PostgreSQL 19.0 (RizzDB)"` across `crates/rizzdb-server/src/protocol.rs`,
    `crates/rizzdb-query/src/sql/expr_eval.rs`, and `crates/rizzdb-query/src/sql/pg_catalog.rs`.
  - Testing `psql 19.0` against `server_version_num = 190000` caught PG 18/19 reflection columns
    (`pg_constraint.conperiod`, `pg_publication_rel.prexcept`); added `pg_constraint.conenforced`
    (`true`), `pg_constraint.conperiod` (`false`), `pg_publication_rel.prexcept`, and
    `pg_publication.puballsequences`.
- **CI, tooling & docs:**
  - Updated `.github/workflows/nightly.yml` so `pg-compat` runs back on `ubuntu-latest` with
    PGDG `postgresql-19` (`--pg-bin /usr/lib/postgresql/19/bin --expect-pg-major 19`) and
    `orm-compat` installs PGDG `postgresql-client-19` (`psql 19`).
  - Updated `find_pg_bin` in `scripts/verify-pg-compat.py` to sort PG majors numerically, and
    synced `docs/postgresql-compatibility.md`, `docs/testing.md`, and `scripts/pg_pci_scorecard.py`.
- **Verification:**
  - `scripts/check-scripts.py` (54 Python files + 1 shell script): all passed.
  - `scripts/check-closeout.py --fast`: **1,466 / 1,466 passed** (0 slow) in 82.0 s.
  - Live `scripts/verify-pg-compat.py --pg-bin /usr/lib/postgresql/19/bin --expect-pg-major 19`:
    **3,258 passed, 0 failed** in 47.2 s against `PostgreSQL 19.0 (Ubuntu 19.0-2.pgdg24.04+1)`
    (`server_version_num=190000`).
  - Live `scripts/verify-orm-compat.py --require-all` with `psql 19.0`: **322 passed, 51
    categorized skips, 0 failed**.

