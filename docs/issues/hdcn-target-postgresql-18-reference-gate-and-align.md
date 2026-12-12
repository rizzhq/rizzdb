---
id: ISS-hdcn
title: "Target PostgreSQL 18 reference gate and align advertised server_version and pg_catalog"
status: planned
priority: P2
milestone: MS-0023
depends: []
created: 2026-12-12
---

# ISS-hdcn — Target PostgreSQL 18 reference gate and align advertised server_version and pg_catalog

## Goal

`MS-0027` pinned the live differential gate to PostgreSQL 16 (running on `ubuntu-24.04` in
`.github/workflows/nightly.yml`) while `rizzdb-server` still advertises
`server_version = "15.0 (RizzDB)"` / `server_version_num = "150000"` in
`crates/rizzdb-server/src/protocol.rs` and `crates/rizzdb-query/src/sql/expr_eval.rs`.

Move RizzDB's reference target and advertised wire identity to the latest major PostgreSQL release
(**PostgreSQL 18**):

1. **Upgrade the pinned differential reference to PostgreSQL 18:**
   - Update `.github/workflows/nightly.yml` (`pg-compat`) back to `ubuntu-latest` (Ubuntu 26.04,
     which ships `postgresql-18` natively) with `--expect-pg-major 18` and update
     `docs/postgresql-compatibility.md` accordingly.
   - Re-verify all 32 `tests/pg_regress/*.sql`, 7 `tests/pg_isolation/*.spec`, SQLancer
     TLP/NoREC/DQE/SQLsmith, Hermitage + Elle, and `pgwire` checks against live PostgreSQL 18
     with 0 failures, resolving any PG 16 → PG 18 semantic or SQLSTATE differences.
2. **Align advertised `server_version` and virtual `pg_catalog`:**
   - Bump `server_version` to `"18.0 (RizzDB)"` and `server_version_num` to `"180000"` across
     `rizzdb-server` startup `ParameterStatus`, `SHOW server_version[ _num]`, `current_setting()`,
     and `pg_settings`.
   - Audit and fill any `pg_catalog` columns queried by `psql 18`, SQLAlchemy 2.x `inspect()`,
     Drizzle ORM, and `sqlx` when `server_version_num >= 180000` (e.g., `pg_constraint.conenforced`
     and any PG 16–18 reflection columns) so `verify-orm-compat.py --require-all` passes with 0
     failures against `psql 18`.

## Tests

- `scripts/verify-pg-compat.py --expect-pg-major 18` passes with 0 failures locally and in hosted
  `nightly.yml` (`pg-compat` on `ubuntu-latest`).
- `scripts/verify-orm-compat.py --require-all` passes with 0 failures with `psql 18`, SQLAlchemy,
  Drizzle, `sqlx`, and `psycopg` when `server_version_num = 180000`.
- Unit tests in `rizzdb-server` and `rizzdb-query` verifying `server_version` /
  `server_version_num` consistency and new `pg_catalog` columns.

