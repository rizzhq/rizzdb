---
id: ISS-f3ny
title: "Preserve implicit transaction atomicity for pgwire Simple Query batches and Extended Query pipelines"
status: done
priority: P0
milestone: MS-0027
depends: []
created: 2026-12-12
closed: 2026-12-12
---

# ISS-f3ny — Preserve implicit transaction atomicity for pgwire Simple Query batches and Extended Query pipelines

## Goal

A client can observe a durable partial write after receiving an error for an implicit
transaction. On both layouts a single Simple Query containing two inserts of the same
primary key leaves the first row visible to a second connection after 23505. Sending the
two statements in one psycopg pipeline without an intervening Sync gives the same result.
PostgreSQL 16.2 retains neither row. See [Astra's evidence](../reviews/2026-12-12-astra.md)
and [probe](../reviews/2026-12-12-astra/probe.py).

Make an implicit group of ordinary DML atomic until the end of one Simple Query message
or Extended Query Sync boundary. Preserve explicit transaction control and the successful
commit of an earlier group separated by Sync. Define safe behavior for statements that
cannot join an implicit group before accepting partial writes.

## Behavior

- `SessionState` tracks an explicit three-state `TxnMode` (`None`, `Explicit`, `Implicit`) instead
  of overloading `txn: Option<OwnedTxn>`.
- **Multi-statement Simple Query (`Q` with > 1 statement):** the first ordinary DML (`INSERT`,
  `UPDATE`, `DELETE`, `TRUNCATE`) or `COPY ... FROM STDIN` while idle starts a `TxnMode::Implicit`
  transaction. Subsequent DML, `SELECT`/`EXPLAIN` (read-your-writes), `TRUNCATE`, and `COPY` join
  the same transaction. If every statement succeeds, the implicit transaction commits once at the
  end of the `Q` message before `ReadyForQuery('I')`. Any statement error, parse error,
  cancellation, or disconnect aborts and drops the implicit transaction with zero durable writes
  and leaves the connection idle (`ReadyForQuery('I')`). Single-statement `Q` keeps existing
  fast paths (`begin_read_only()` for `SELECT`, direct `bulk_load` for eligible `COPY`).
- **Extended Query (`P`/`B`/`D`/`E`/`C`/`H`/`S`):** the first DML (`INSERT`, `UPDATE`, `DELETE`,
  `TRUNCATE`) or `COPY ... FROM STDIN` `Execute` while idle starts `TxnMode::Implicit` and keeps it
  open across subsequent messages and `Flush` (`H`) until `Sync` (`S`). On `Sync`, the implicit
  transaction commits (returning an error response if commit fails or was cancelled) before
  `ReadyForQuery('I')`. Any `Parse`, `Bind`, `Describe`, `Execute`, or `Close` error, cancellation,
  or disconnect before `Sync` rolls back the implicit transaction, skips remaining pipeline
  messages until `Sync`, and returns `ReadyForQuery('I')`. An earlier group closed by `Sync`
  remains durably committed when a later group fails.
- **Explicit transaction control:** `BEGIN` promotes an active `TxnMode::Implicit` transaction to
  `TxnMode::Explicit` without notice (matching PostgreSQL); `COMMIT` / `ROLLBACK` end either an
  explicit or implicit transaction; `SAVEPOINT` / `RELEASE` / `ROLLBACK TO` require an explicit
  transaction block (`25P01` otherwise, rolling back any active implicit transaction).
- **Non-transactional statements in an implicit group:** catalog DDL (`CREATE`/`DROP`/`ALTER`),
  maintenance (`CHECKPOINT`/`COMPACT`), `BACKUP`, and `DISCARD ALL` cannot join an active implicit
  transaction and are rejected with SQLSTATE `25001` *before* executing or committing anything,
  rolling back all prior uncommitted writes in the implicit group. Maintenance, `BACKUP`, and
  `DISCARD ALL` are also rejected with `25001` in any multi-statement Simple Query.

## Tests

- Assert the SQLSTATE, ReadyForQuery state and rows visible from an independent connection
  after success, constraint failure, parse/bind failure, cancellation and disconnect.
- Exercise row and column tables, both protocols, Flush versus Sync, explicit transaction
  control, read-your-writes, repeated use of the same connection and restart. Include the
  split-Sync control and the explicit rollback control from the probe.

## Outcome

Delivered as specified:
- Added `PreparedSql::is_dml()` (`INSERT`/`UPDATE`/`DELETE`/`TRUNCATE`) and
  `PreparedSql::is_catalog_ddl()` (non-transactional `CREATE`/`DROP`/`ALTER`) in
  `crates/rizzdb-query/src/sql/mod.rs`, keeping `TRUNCATE` transactional inside MVCC transactions.
- Introduced a three-state `TxnMode` (`None`, `Explicit`, `Implicit`) in
  `crates/rizzdb-server/src/protocol.rs` so multi-statement Simple Query batches and Extended
  Query pipelines hold DML/`COPY` in an implicit transaction across `Flush` until end-of-query /
  `Sync`, commit atomically at the boundary (handling commit-time `40001` and cancellation), roll
  back with zero durable writes and `ReadyForQuery('I')` on any `Parse`/`Bind`/`Describe`/
  `Execute`/`Close`/statement/cancel/disconnect failure, preserve explicit `BEGIN`/`COMMIT`/
  `ROLLBACK`/`SAVEPOINT` semantics (`BEGIN` promotes `Implicit` to `Explicit`; `SAVEPOINT`
  requires `Explicit`), and reject non-transactional catalog DDL, `CHECKPOINT`/`COMPACT`,
  `BACKUP`, and `DISCARD ALL` with `25001` before accepting partial writes.
- Added 4 end-to-end integration tests in `crates/rizzdb-server/tests/suite/implicit_txn.rs`
  covering `row` and `column` layouts, independent-reader visibility, MVCC `read_write` pin
  release, `Flush` vs. `Sync`, parse/bind/describe/close/constraint failures, `UPDATE`/`DELETE`/
  `TRUNCATE`/`COPY` pipelines, `40001` commit conflict, deterministic `CancelRequest`, disconnect,
  explicit rollback and split-`Sync` controls, connection reuse, and restart durability.
- Independent fresh-subagent adversarial review found 0 P0 defects; all P1 test-coverage and
  determinism findings plus a defensive savepoint-clear hardening were incorporated.
- **Verification gate:** `scripts/check-closeout.py --fast` (1,455 passed, 0 failed),
  `cargo nextest run -p rizzdb-server` (39/39 passed), live PostgreSQL 16.16
  `scripts/verify-pg-compat.py` (361/361 passed), and live Astra `probe.py` against PG 16.16
  (`simple`, `pipeline`, `explicit`, `pipeline_tx`, `pipeline_sync`, `restart`, and `backup`
  all match PG 16.16 across `row` and `column`); push CI watched via `scripts/watch-ci.py`.
