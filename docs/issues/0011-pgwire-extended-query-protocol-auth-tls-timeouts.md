---
id: ISS-0011
title: "pgwire Extended Query Protocol, auth/TLS & timeouts"
status: done
priority: P1
milestone: MS-0007
depends: [ISS-0009]
closed: 2026-12-06
---

# ISS-0011 — pgwire Extended Query Protocol, auth/TLS & timeouts

## Goal

- Extended Query Protocol (`Parse`/`Bind`/`Execute`/`Describe`) and server-side prepared
  statements for `psycopg`/`sqlx`/`tokio-postgres`; authentication & TLS; online backup command
  over the server; connection and idle-transaction timeouts; metrics endpoint.

## Outcome

- Implemented PostgreSQL v3 Extended Query Protocol (`Parse`, `Bind`, `Describe` Statement/Portal,
  `Execute` with `max_rows` and `PortalSuspended`, `Close`, `Flush`, `Sync`, error recovery via
  `skip_until_sync` and aborted-transaction `ReadyForQuery('E')` / `25P02` with immediate MVCC
  snapshot-pin release) in `crates/rizzdb/src/server/{mod,wire,protocol}.rs`, backed by
  `PreparedSql::describe` (`crates/rizzdb-query/src/sql/describe.rs`) and centralized PG wire
  codecs in `crates/rizzdb-core/src/types.rs` (ADR-0026).
- Added constant-time password authentication (`AuthenticationCleartextPassword`, `FATAL 28P01`),
  `rustls` TLS upgrade (`SSLRequest` -> `'S'`) with `--require-tls` enforcement (`FATAL 28000`),
  connection timeout (`57P01`) and idle-in-transaction timeout (`25P03`, releasing snapshot pins),
  online `BACKUP [DATABASE] TO '<dir>'` over pgwire, and HTTP metrics/health endpoint
  (`/metrics`, `/metrics.json`, `/healthz`) exposing `DatabaseMetrics` + server counters.
- Verified with offline integration tests (`crates/rizzdb/tests/pgwire_extended.rs`, 5 tests;
  `crates/rizzdb`: 30/30 pass) and live GitHub Actions E2E (`PG Drivers E2E`, run `47710178692`)
  exercising real `psycopg` v3 (TLS `verify-full`, password auth, binary & text Extended Query,
  transactions, expression aggregates, `IF NOT EXISTS`, `BACKUP`, `/metrics`), `tokio-postgres`,
  and `sqlx::PgPool`.
