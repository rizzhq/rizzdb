---
id: ISS-hdcn
title: "Target PostgreSQL 19 reference gate and align advertised server_version and pg_catalog"
status: planned
priority: P2
milestone: MS-0023
depends: []
created: 2026-12-12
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
