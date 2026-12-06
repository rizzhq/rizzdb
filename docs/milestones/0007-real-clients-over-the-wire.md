---
id: MS-0007
title: "Real clients over the wire"
status: done
created: 2026-12-03
closed: 2026-12-06
---

# MS-0007 — Real clients over the wire

## Goal

PostgreSQL drivers (`psycopg`, `sqlx`, `tokio-postgres`) work against the server, with
authentication, TLS and timeouts; the embedding API is complete; and the standing GCE comparison
table includes PostgreSQL, SQLite, and DuckDB.

## Exit criteria

**Approved by the user on 2026-12-06.** Changing a criterion is the user's decision (`AGENTS.md`).

| # | Criterion | Target |
| --- | --- | --- |
| E1 | Real PostgreSQL drivers over Extended Query (ISS-0011) | Automated end-to-end tests with real drivers (`tokio-postgres` / `sqlx` in Rust and `psycopg` in Python) pass against `rizzdb-server`: parameterized queries (`Parse`/`Bind`/`Execute`/`Describe`), server-side prepared statements, transactions (`BEGIN`/`COMMIT`/`ROLLBACK`), DDL/DML, and error recovery without protocol desync. |
| E2 | Auth, TLS, timeouts, and operational server commands (ISS-0011) | Server supports password authentication and TLS (rejecting unauthenticated/plaintext connections when required), enforces connection and idle-in-transaction timeouts (releasing transaction pins so GC/WAL are not stalled), supports online backup, and exposes a metrics endpoint. |
| E3 | Embedding API and unified metrics surface (ISS-0028) | `Session::read_at` and `Session::sync` are exposed on `rizzdb`, alongside a unified metrics/observability snapshot (including GC pass count and WAL bytes retained beside `wal_appended_bytes`) usable both in-process and via the server's metrics endpoint. |
| E4 | SQL compatibility for clients and ORMs (ISS-0073) | Aggregates accept arbitrary scalar row expressions (`SUM(qty * unit_price_cents)`, etc.) and `CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS` work idempotently (including over pgwire). |
| E5 | GCE standing comparison table (ISS-0013) | The standing comparison suite runs reproducibly on a dedicated GCE VM covering PostgreSQL (4-thread OLTP), SQLite (1M rows), and DuckDB (10M analytics), producing the first dated GCE host column and per-command wall times in `docs/experiments/comparison-table.md`. |

## Protocol

- **E1–E2 (pgwire and server operations):** Integration tests spawning `rizzdb-server` on loopback
  (TCP and TLS), exercised directly by real `tokio-postgres`/`sqlx` and `psycopg` clients, plus
  timeout and abort tests verifying snapshot-pin release and idle-transaction rollback.
- **E3–E4 (embedding API and SQL):** Workspace unit, integration, and differential tests, plus the
  full closeout matrix (`scripts/check-closeout.py`) at issue close.
- **E5 (GCE standing comparison table):** Measured on a dedicated GCE host (separate from the
  production demo) per `docs/experiments/comparison-table.md` with pinned reference engine versions
  (selecting DuckDB CLI releases deterministically without GitHub API), storing raw results and a
  per-command wall-time table in the repository.

## Outcome

All five exit criteria met on 2026-12-06:

- **E1–E2 (`ISS-0011`):** Full pgwire v3 Extended Query (`Parse`/`Bind`/`Describe`/`Execute`/`Close`/`Flush`/`Sync`), password auth, TLS (`rustls`), connection & idle-in-transaction timeouts with pin release, online `BACKUP`, and HTTP `/metrics` verified end-to-end against real `psycopg` v3, `tokio-postgres`, and `sqlx::PgPool` (`PG Drivers E2E` green).
- **E3 (`ISS-0028`):** `Session::read_at`, `Session::sync`, and unified `DatabaseMetrics` shipped.
- **E4 (`ISS-0073`):** Aggregates over arbitrary scalar expressions and `CREATE TABLE/INDEX IF NOT EXISTS` shipped.
- **E5 (`ISS-0013`):** Full GCE `c3-standard-4-lssd` standing comparison table completed (`Bench` run `47711429525`, `status=ok`, `results_agree=true`), recorded in [comparison-table.md](../experiments/comparison-table.md) and [issue-13-results.md](../experiments/issue-13-results.md).
