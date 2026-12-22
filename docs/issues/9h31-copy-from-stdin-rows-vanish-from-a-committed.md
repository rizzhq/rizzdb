---
id: ISS-9h31
title: "Extract unified SqlSession state machine into rizzdb-query (PG TBlockState/FirstSnapshotSet model)"
status: done
priority: P0
milestone: MS-0042
depends: [ISS-20c3]
created: 2026-12-21
adrs: [ADR-0097]
closed: 2026-12-22
---

# ISS-9h31 — Extract unified SqlSession state machine into rizzdb-query (PG TBlockState/FirstSnapshotSet model)

## Goal

Addresses findings 3 (`TXN-copy-lost-on-lock-retry`) and 27 (`SAVEPOINT` retry panic, spurious
`40001` on `COPY` during unrelated `CREATE TABLE`) of the
[2026-12-21 review](../reviews/2026-12-21-claude.md), plus the server/embedded session divergence
found in our codebase audit:

1. **Unified `SqlSession` in `rizzdb-query` (PG `TBlockState` + `FirstSnapshotSet`):**
   Inspired by `refs/postgres/src/backend/access/transam/xact.c:160-222, 5125-5164` and
   `refs/postgres/src/backend/utils/time/snapmgr.c:193-201, 333`:
   - Move the transaction block state machine (`Idle`/`Implicit`/`Explicit`/`Aborted`), savepoint
     stack, `FirstSnapshotSet` tracking, ADR-0082 lock-wait retry loop (allocating a fresh
     `Statement` per retry), `SessionGucs`, and `SessionSeqState` out of
     `crates/rizzdb-server/src/protocol.rs` into a shared `SqlSession` in `rizzdb-query`, used by
     both `rizzdb-server` and embedded `rizzdb::Connection`.
   - Derive `can_retry_fresh_snapshot()` directly from `Txn` (empty write set, no spill, no
     savepoints, no staged DDL, no locks, no prior snapshot read recorded inside `Txn`) — never a
     hand-maintained flag per protocol handler.
2. **Fix all statement-kind & implicit-transaction gaps:**
   - `COPY FROM STDIN`, `SAVEPOINT`, `stream_prepared_select` (before streaming row 0), and
     `COPY TO STDOUT` (before streaming row 0) all mark the transaction snapshot as used so a
     subsequent lock-wait conflict never silently drops rows or desyncs savepoints.
   - Open an implicit transaction for `SELECT` and `SELECT ... FOR UPDATE/SHARE` in multi-statement
     Simple Query and Extended Query pipelines so row locks and snapshots hold across the batch.
   - Fix `COPY` catalog validation (`copy.rs:1390, 1470`) to check the target table's shape/index
     versions instead of whole-catalog version so concurrent `CREATE TABLE` of an unrelated table
     does not spuriously abort `COPY` with `40001`.
3. **Close embedded API gaps (`rizzdb-query/src/sql/ddl.rs` & `rizzdb/src/lib.rs`):**
   - Run `SELECT ... FOR UPDATE/SHARE` in a read-write transaction in `exec_stmt_on_engine` (fixing
     `25006` failure on embedded autocommit), wire ADR-0082 retry into autocommit DML, close the
     FK/CHECK read-then-drop TOCTOU window before DDL, make `TRUNCATE ... RESTART IDENTITY` atomic
     in one transaction, and preserve `seq_state` in `Database::execute_with_timeout` and
     `PreparedStatement`.

Reproducers: [`TXN-copy-lost-on-lock-retry.py`](../reviews/2026-12-21-claude/TXN-copy-lost-on-lock-retry.py),
[`TXN-savepoint-retry-panic.py`](../reviews/2026-12-21-claude/TXN-savepoint-retry-panic.py).

When this closes: both reproducers pass, `protocol.rs` delegates transaction lifecycle and retry to
`SqlSession`, embedded and `pgwire` paths share identical retry/locking/savepoint semantics, and
`SimExecutor`/model tests can drive `SqlSession` directly.

## Behavior

1. **`Txn`-level retryability & snapshot-usage invariant (`crates/rizzdb-txn/src/txn/mod.rs`):**
   - `TxnMutableState` holds `snapshot_used: AtomicBool` (automatically reset to `false` by
     `rollback_to_fresh_snapshot`).
   - `Txn::mark_snapshot_used(&self)`, `Txn::snapshot_used(&self)`, `Txn::has_row_locks(&self)`,
     and `Txn::can_retry_fresh_snapshot(&self)` derive fresh-snapshot retry eligibility directly
     from engine state (`!snapshot_used && !has_changes && savepoints.is_empty() && !has_row_locks`).
   - `Txn::savepoint(&mut self)` marks the snapshot used immediately.
2. **Table-scoped schema stability check (`crates/rizzdb-txn/src/catalog.rs`, `bulk_load.rs`, `copy.rs`):**
   - `Catalog::table_schema_unchanged_since(from_ver, to_ver, table)` returns `true` whenever
     `table` was neither dropped nor had its `TableDef` or live index set changed in
     `(from_ver, to_ver]`.
   - `Txn::table_schema_unchanged_since(table, since)` and `Engine::bulk_load_try_with_mode_bounded`
     use this table-scoped check so concurrent `CREATE TABLE`/`DROP TABLE` of unrelated tables
     never spuriously aborts `COPY` with `40001` (`SchemaChanged`).
3. **Unified `SqlSession` in `rizzdb-query` (`crates/rizzdb-query/src/session.rs`):**
   - Implements PostgreSQL-style `TxnBlockState` (`Idle`, `Implicit`, `Explicit`, `Aborted`),
     savepoint stack, `SessionGucs` / `GucValues`, `SessionSeqState`, and `ADR-0082` lock-wait
     retry (capturing `tx.can_retry_fresh_snapshot()` before executing and allocating a fresh
     `Statement` per retry attempt).
   - Both `rizzdb-server` (`SessionState`) and embedded `rizzdb::Connection` delegate transaction
     lifecycle, savepoints, sequence state, and retry to `SqlSession`.
   - `COPY FROM STDIN`, `COPY TO STDOUT` (before row 0), `SAVEPOINT`, and `stream_prepared_select`
     (before row 0) all mark the transaction snapshot used.
   - Multi-statement Simple Query and Extended Query pipelines open an `Implicit` transaction for
     `SELECT` and `SELECT ... FOR UPDATE/SHARE` as well as DML and catalog DDL so row locks and
     snapshots hold across the batch until statement-end / `Sync`.
4. **Embedded API parity (`crates/rizzdb-query/src/sql/ddl.rs`, `crates/rizzdb/src/lib.rs`):**
   - `exec_stmt_on_engine` runs `SELECT ... FOR UPDATE/SHARE` in a read-write transaction with
     `ADR-0082` retry, wires `ADR-0082` retry into autocommit DML, runs `DROP INDEX`,
     `ALTER TABLE`, and `TRUNCATE [RESTART IDENTITY]` inside one atomic transaction (closing the
     FK/CHECK read-then-drop TOCTOU window and making `TRUNCATE ... RESTART IDENTITY` atomic).
   - `Database::execute_with_timeout` and `PreparedStatement` preserve `SessionSeqState`.

## Tests

- `rizzdb-query` unit/integration tests (`session` & `ddl_dml`):
  1. Direct `SqlSession` state-machine tests covering `Idle`/`Implicit`/`Explicit`/`Aborted`
     transitions, savepoints, `can_retry_fresh_snapshot` after `COPY`/writes/`SAVEPOINT`/`SELECT`,
     and fresh `Statement` per retry.
  2. Embedded `Database::execute` / `Connection::execute` tests for autocommit `SELECT ... FOR UPDATE`
     (no `25006`), autocommit DML lock-wait retry, `TRUNCATE ... RESTART IDENTITY` atomicity, and
     `Database::execute_with_timeout` + `PreparedStatement` preserving `currval`/`lastval`.
- `rizzdb-server` integration tests (`crates/rizzdb-server/tests/suite/`):
  3. `TXN-copy-lost-on-lock-retry` regression: `BEGIN; COPY ... FROM STDIN; UPDATE ...` (blocking
     on another session's row lock that commits) returns `40001` instead of silently wiping `COPY`
     rows.
  4. `TXN-savepoint-retry-panic` regression: `BEGIN; SAVEPOINT s; UPDATE ...` (blocking on lock
     that commits) returns `40001` cleanly without panicking; `ROLLBACK TO SAVEPOINT s` succeeds
     and leaves session healthy.
  5. `COPY FROM STDIN` (both small prefix and bulk-load path) succeeds concurrently with
     `CREATE TABLE unrelated (...)` (zero spurious `40001`), while `ALTER TABLE` on the target
     table still fails with `40001`.
  6. Multi-statement Simple Query (`SELECT ... FOR UPDATE; UPDATE ...`) and Extended Query
     pipeline (`SELECT ... FOR UPDATE` + `UPDATE` + `Sync`) hold the row lock across statements in
     an implicit transaction.
  7. Streaming `SELECT` inside `BEGIN` marks snapshot used before row 0 so a subsequent lock-wait
     conflict never retries onto a newer snapshot.

## Outcome

- Extracted the unified PostgreSQL-style `SqlSession` state machine (`TxnBlockState::{Idle,
  Implicit, Explicit, Aborted}`, savepoint stack, `SessionGucs` / `GucValues`, `SessionSeqState`,
  and ADR-0082 lock-wait retry with fresh `Statement` allocation per attempt) into
  `crates/rizzdb-query/src/session.rs` (`ADR-0097`).
- Moved fresh-snapshot retry eligibility into `Txn` (`TxnMutableState::snapshot_used`,
  `Txn::can_retry_fresh_snapshot()`, `Txn::savepoint()` marking snapshot used immediately, and
  `SqlSession::execute_prepared` marking snapshot used on both success and non-retried failure).
- Migrated both `rizzdb-server` (`SessionState` in `protocol.rs`) and embedded `rizzdb::Connection`
  onto `SqlSession`, removing ~480 lines of duplicated session/GUC/retry state; `COPY FROM STDIN`,
  `COPY TO STDOUT`, and `stream_prepared_select` mark `snapshot_used` before row 0; multi-statement
  Simple Query and Extended Query pipelines open implicit transactions for all non-maintenance SQL
  statements including `SELECT` and `SELECT ... FOR UPDATE/SHARE`.
- Added table-scoped `Catalog::table_schema_unchanged_since` (`O(log N + Δ)` via `partition_point`)
  and `Txn::table_schema_unchanged_since` (using effective catalog overlay) across `bulk_load.rs`
  (using `section.catalog` directly) and `copy.rs` so unrelated concurrent DDL no longer aborts
  `COPY` with `40001`.
- Made `Parsed::is_locking_select()` recursively inspect CTEs, derived tables, subqueries, unions,
  and `EXPLAIN ANALYZE`; routed locking queries in `exec_stmt_on_engine`, `Database::query`, and
  `PreparedStatement::query` through read-write transactions with ADR-0082 retries; made `DROP
  INDEX`, `ALTER TABLE`, and `TRUNCATE [RESTART IDENTITY]` atomic single-transaction operations
  with transient `WriteConflict`/`SnapshotTooOld` retries; preserved `SessionSeqState` in
  `Database::execute_with_timeout` and `PreparedStatement`.
- Fresh-agent concurrency & state review (`55978a655b7ae50805a1d9437274ecf1`) surfaced 10 valid
  findings (embedded failing-first-stmt snapshot advance, `Txn::savepoint` + `RELEASE SAVEPOINT`,
  fixed wall-clock deadline across retries, recursive `is_locking_select` + `Database::query` /
  `PreparedStatement::query` / `EXPLAIN ANALYZE`, autocommit DDL retries, staged-DDL catalog view,
  `section.catalog` in `bulk_load.rs`, `Arc<TcpStream>`, `partition_point`, and deterministic
  test strengthening) — all resolved and verified.


