---
id: ISS-2wpb
title: "Streaming pgwire result sets and connection-pooler protocol compatibility"
status: done
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
closed: 2026-12-11
---

# ISS-2wpb — Streaming pgwire result sets and connection-pooler protocol compatibility

## Goal

Production cloud web services running multiple pods against a hosted `rizzdb-server` rely on
connection pools (`sqlx::PgPool`, `deadpool-postgres`, `psycopg_pool`, PgBouncer) and cannot
afford full in-memory result buffering on large analytical queries:

1. Stream `DataRow` frames in bounded batches over `pgwire` instead of materializing entire result
   sets in RAM before sending the first byte.
2. Handle common pooler and driver session-management statements cleanly (`SET`, `SHOW`,
   `RESET ALL`, `DISCARD ALL`, `DEALLOCATE [ALL]`, `LISTEN`/`UNLISTEN` clean errors) and verify
   E2E with `sqlx::PgPool` and `psycopg_pool`.

## Behavior

- **Streaming `PreparedSql::stream_query` (`rizzdb-query`) & `ResultBatch::rows` (`rizzdb-core`):**
  - `ResultBatch::rows(&self) -> Rows<'_>` exposes zero-allocation row views for a single batch.
  - `PreparedSql::is_select(&self) -> bool` and `PreparedSql::stream_query(&self, reader, params, on_columns, on_batch) -> Result<usize>` stream `ResultBatch`es directly from `exec::run_each` (plain scans with optional `WHERE`/`LIMIT`/`OFFSET`) and `vec_expr::try_stream_scan_vectorized` (vectorized expression scans) without accumulating all output batches in RAM or charging accumulated output rows to `QueryMemoryPool`. Pipeline-breaking plans (`ORDER BY`, `GROUP BY`, `DISTINCT`, `JOIN`, subqueries) emit their batches via `on_batch` and drop each batch immediately.
- **Streaming `DataRow` frames in `rizzdb-server`:**
  - Simple Query (`Q`) and unbounded Extended Query (`E` with `max_rows == 0`) stream `SELECT` results through `PreparedSql::stream_query`, writing `DataRow` frames directly to the 16 KiB buffered `ClientStream` so bytes flush to the socket incrementally while holding at most one scan batch in RAM.
  - Bounded partial portal fetches (`Execute` with `max_rows > 0`) retain existing `PortalSuspended` + `QueryMemoryPool` reservation semantics.
  - Mid-stream transport write failures abort execution immediately without reading remaining batches; mid-stream query errors emit PostgreSQL `ErrorResponse` and abort the active transaction as required by v3.0 wire protocol.
- **Session GUCs & pooler control commands (`rizzdb-server`):**
  - Track per-connection session parameters (`application_name`, `client_encoding`, `DateStyle`, `IntervalStyle`, `TimeZone`, `search_path`, `extra_float_digits`, `client_min_messages`, `bytea_output`) initialized from `StartupMessage` parameters.
  - `SET [SESSION] <param> (= | TO) <value | DEFAULT>`, `SET TIME ZONE <value | DEFAULT | LOCAL>`, and `SET NAMES '<encoding>'` update supported session GUCs and emit `ParameterStatus` (`S`) when report parameters change; unsafe/unsupported overrides (`SET TRANSACTION ...`, `SET statement_timeout`, `SET default_transaction_read_only = on`, non-UTF8 `client_encoding`, `standard_conforming_strings = off`) fail with SQLSTATE `0A000`.
  - `SHOW <param>` returns live session/server values (`server_version`, `server_version_num`, `transaction_isolation`, `default_transaction_isolation`, `transaction_read_only`, `default_transaction_read_only`, `server_encoding`, `client_encoding`, `standard_conforming_strings`, `integer_datetimes`, `DateStyle`, `IntervalStyle`, `TimeZone`, `application_name`, `search_path`, `extra_float_digits`, `client_min_messages`, `bytea_output`, `statement_timeout`, `max_identifier_length`, `is_superuser`, `in_hot_standby`); `SHOW ALL` returns `(name, setting, description)`; unknown parameters fail with SQLSTATE `42704`.
  - `RESET <param>`, `RESET TIME ZONE`, and `RESET ALL` restore default session values and emit updated `ParameterStatus` messages (`CommandComplete("RESET")`).
  - `DISCARD ALL` (rejected inside an active transaction with SQLSTATE `25001`), `DISCARD PLANS`, `DISCARD SEQUENCES`, and `DISCARD TEMP[ORARY]` clear statements/portals/session GUCs cleanly.
  - `DEALLOCATE [PREPARE] ALL` returns `CommandComplete("DEALLOCATE ALL")`; `DEALLOCATE [PREPARE] <name>` removes the named statement and returns `CommandComplete("DEALLOCATE")`.
  - `LISTEN`, `UNLISTEN`, and `NOTIFY` return a clean `Error::Unsupported` (SQLSTATE `0A000`).

## Tests

- Bounded-memory streaming test in `crates/rizzdb-server/tests/suite/pgwire_basic.rs`: scan a multi-MiB table over both Simple Query and Extended Query (`max_rows = 0`) with a small `query_memory_limit` (far smaller than the total serialized/columnar result size), verifying all rows arrive intact without `MemoryBudgetExceeded`, plus streaming with `LIMIT`/`OFFSET` and vectorized expressions (`SELECT id, v + 1, payload FROM ...`).
- Session GUC & pooler control command tests in `crates/rizzdb-server/tests/suite/pgwire_basic.rs`: `SET` / `SHOW` / `SHOW ALL` / `RESET` / `RESET ALL` / `DISCARD ALL` (idle + inside `BEGIN` -> `25001`) / `DISCARD PLANS` / `DEALLOCATE [ALL]` / `LISTEN` / `UNLISTEN` / `NOTIFY` (`0A000`) / startup parameter propagation / `ParameterStatus` emission.
- Real driver E2E in `scripts/test-pg-drivers.py`: extend Rust `sqlx::PgPool` tests (concurrent pool queries, `SET`/`SHOW`/`RESET ALL`/`DISCARD ALL`/`DEALLOCATE ALL`, large streaming query) and Python `psycopg_pool` tests (pool checkout/reset/return, concurrent workers, streaming large query).

## Outcome

Delivered as specified:

- Added `ResultBatch::rows` (`rizzdb-core`) and `PreparedSql::is_select` / `PreparedSql::stream_query` with `StreamItem` (`rizzdb-query`), streaming batches through `exec::run_each` (plain scans with optional `LIMIT`/`OFFSET`) and `vec_expr::try_stream_scan_vectorized` (vectorized expression scans) without accumulating full `ResultSet`s in RAM.
- Wired Simple Query (`Q`) and unbounded Extended Query (`E`, `max_rows == 0`) `SELECT` execution in `rizzdb-server` directly through `stream_prepared_select`, emitting `DataRow` frames incrementally through `ClientStream`'s 16 KiB write buffer while preserving `PortalSuspended` + `QueryMemoryPool` accounting for bounded cursor fetches (`max_rows > 0`).
- Added per-connection `SessionGucs` initialized from `StartupMessage` parameters with PostgreSQL `reset_val` semantics, supporting `SET [SESSION]`, `SET TIME ZONE`, `SET NAMES`, `SHOW <param>`, `SHOW ALL`, `RESET <param|ALL|TIME ZONE>`, `DISCARD ALL|PLANS|SEQUENCES|TEMP[ORARY]` (rejecting `DISCARD ALL` inside active transactions with SQLSTATE `25001`), `DEALLOCATE [PREPARE] [ALL|<name>]`, `CLOSE ALL`, `ParameterStatus` updates, and clean `0A000` errors for `LISTEN`/`UNLISTEN`/`NOTIFY`.
- Verified locally with `scripts/check-closeout.py --fast` (1,393/1,393 `[profile.ci]` tests passed; 22/22 `rizzdb-server` tests in `3.56s` after adding `TCP_NODELAY` to `PgClient`), `CHECK_SCRIPTS_SKIP_SHELLCHECK=1 scripts/check-scripts.py` (shellcheck not run), and `scripts/test-pg-drivers.py` against a live `rizzdb-server` (`psycopg` v3 + `psycopg_pool`, `tokio-postgres`, and `sqlx::PgPool` all PASS).
