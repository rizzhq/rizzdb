# ADR-0112 — Pull-based resumable portals and embedded facade parity

- **Status:** accepted
- **Created:** 2026-12-23
- **Amends:** [ADR-0039](0039-owned-sessions-and-engine-close.md), [ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md), [ADR-0097](0097-unified-sqlsession-state-machine-in-rizzdb-query.md)
- **Related:** [ADR-0078](0078-physical-execution-is-push-pipelines-of-sources.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0109](0109-transactional-guc-stack-unified-constraints-and.md)

## Context

`rizzdb-server` previously streamed `SELECT` results only when `Execute` specified `max_rows == 0`
(unbounded). Any `Execute(max_rows > 0)` request fell through to `Prepared::execute_all`,
materializing the entire result set into RAM before sending the first `max_rows` rows. For large
result sets or paginated drivers (`psycopg`, `asyncpg`, `pgx`, JDBC fetch-size), this broke the
O(batch) memory bound and triggered avoidable `53200` (`QueryMemoryPool`) failures.

Meanwhile, the embedded `rizzdb` facade (`crates/rizzdb/src/lib.rs`) had parity gaps with
`rizzdb-server`: `Connection::run_prepared_sql` ignored `SessionGucs` (`search_path`), `Connection`
did not handle `SET` / `SET LOCAL` / `RESET` / `SHOW` / `DISCARD` or cooperative cancellation, and
`Database::{bulk_load_with_mode, insert_rows_with_durability, fts_search}` bypassed `self.statement()`
and `QueryMemoryPool`.

PostgreSQL splits portal execution strategies:
- `PORTAL_ONE_SELECT` runs pull-based (`PortalRunSelect`), advancing the executor only as far as
  `max_rows` requires without materializing the full result set and returning `PortalSuspended`
  when `nprocessed == max_rows` without prematurely peeking the next row.
- `PORTAL_ONE_RETURNING`, locking `SELECT`, and utility commands run to completion into a
  materialized store (`FillPortalStore`) so side effects commit/apply atomically before rows are
  fetched.

## Decision

1. **Pull-based `StreamingPortal` for `PORTAL_ONE_SELECT` (`max_rows > 0`):**
   - For read-only `SELECT` portals on a clean snapshot (`!tx.has_writes() && !tx.has_staged_ddl()`),
     `handle_execute` opens an owned `'static` read-only `OwnedTxn` at the exact same snapshot
     timestamp (`Session::read_at(tx.snapshot_ts())` inside a transaction, or
     `Session::begin_read_only()` outside) and drives `PreparedSql::stream_query` lazily behind a
     demand-driven `Mutex + Condvar` batch channel (`protocol/portal_stream.rs`, zero `unsafe`,
     zero new crates).
   - Each `Execute(max_rows)` slices exact `max_rows` rows from the single in-flight `ResultBatch`
     (metered against `QueryMemoryPool`) and returns `PortalSuspended` as soon as `max_rows` rows
     are emitted without pulling another batch prematurely.
   - Streaming portals are bounded per connection (`MAX_STREAMING_PORTALS_PER_CONN = 4`) and
     server-wide (`max_connections * 2`); dirty transactions, DML `RETURNING`, locking `SELECT`,
     and portals beyond the cap fall back to metered `FillPortalStore` (`PortalResult::Rows`).
   - Dropping/closing a portal or ending/aborting the transaction cancels the channel and joins
     the producer synchronously, releasing its `SnapshotPin` and `MemoryReservation` immediately.

2. **Embedded `rizzdb` facade parity (`crates/rizzdb/src/lib.rs`):**
   - `Connection` wires `SessionGucs` (`search_path`, `SET`, `SET LOCAL`, `RESET`, `SHOW`,
     `DISCARD`) and a cooperative `cancel_handle() -> Arc<AtomicBool>` into every `Statement`.
   - `Database::{bulk_load_with_mode, insert_rows_with_durability, fts_search}` honor
     `QueryMemoryPool` and `statement_timeout`.

## Consequences

- Paginated `Execute(max_rows > 0)` over large tables now runs in O(batch) memory under tight
  `QueryMemoryPool` caps, matching `max_rows == 0`.
- Embedded `rizzdb` and `rizzdb-server` share consistent memory-budget, timeout, cancellation, and
  `SessionGucs` semantics, closing the final `server-ops` oracle gap in `tools/xtask/src/health.rs`.
