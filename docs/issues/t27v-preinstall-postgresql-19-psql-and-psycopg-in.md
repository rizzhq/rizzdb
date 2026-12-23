---
id: ISS-t27v
title: "Preinstall PostgreSQL 19, psql, and psycopg in cloud devbox environment setup"
status: done
priority: P2
depends: []
created: 2026-12-22
closed: 2026-12-23
---

# ISS-t27v — Preinstall PostgreSQL 19, psql, and psycopg in cloud devbox environment setup

## Goal

Cloud devboxes lack PostgreSQL 19 binaries (`initdb`, `postgres`), `psql`, and `psycopg`, causing
`scripts/check-closeout.py --pre-push` step 18 (`compat-smoke`) and live `psql` sub-blocks in
`pgwire_catalog_and_psql_introspection` to skip locally, and preventing independent reviews from
running `scripts/verify-pg-compat.py` against a live PostgreSQL 19 reference instance. This led to
multiple avoidable CI round-trips for PG 19 catalog and wire-OID checks during `MS-0042`.

When this closes:
1. A documented one-command devbox setup (or preinstalled cloud image / `env-setup` script) installs
   PostgreSQL 19 (`postgresql-19`, `postgresql-client-19`) and `psycopg[binary]` + `sqlalchemy` +
   `pytest`.
2. `scripts/check-closeout.py --pre-push` runs `compat-smoke` locally with zero skips on a
   provisioned devbox, and `pgwire_catalog_and_psql_introspection` asserts all `psql` meta-command
   queries directly over `PgClient` even when `psql` is absent.

## Outcome

- Added idempotent one-command devbox setup script `scripts/setup-devbox.py` (`--check`,
  `--dry-run`, `--with-lints`) installing PostgreSQL 19 (`postgresql-19`, `postgresql-client-19`)
  from PGDG and Python compat packages (`psycopg[binary]`, `psycopg_pool`, `sqlalchemy`, `pytest`),
  with unit tests in `scripts/tests/setup_devbox_test.py` and documentation in `docs/testing.md`.
- Extended `pgwire_catalog_and_psql_introspection` in
  `crates/rizzdb-server/tests/suite/pgwire_basic.rs` to assert exact returned rows for `\dt`,
  `\dn`, `\di`, `\d users` (`CHECK`, `users_email_key`, `Referenced by` FK), and `\d orders`
  (outgoing FK) directly over `PgClient`, independent of whether a local `psql` binary is present.
- Provisioned this devbox via `scripts/setup-devbox.py` and verified
  `scripts/check-scripts.py` and `scripts/check-closeout.py --pre-push` (18/18 steps passed in
  198.0 s, including live PostgreSQL 19.0 `compat-smoke`: 3,831 PG-compat + 433 ORM/psycopg
  assertions with zero skips).

