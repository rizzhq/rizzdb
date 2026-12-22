---
id: ISS-t27v
title: "Preinstall PostgreSQL 19, psql, and psycopg in cloud devbox environment setup"
status: planned
priority: P2
depends: []
created: 2026-12-22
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
