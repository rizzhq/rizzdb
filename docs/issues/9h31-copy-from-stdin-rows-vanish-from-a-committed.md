---
id: ISS-9h31
title: "Extract unified SqlSession state machine into rizzdb-query (PG TBlockState/FirstSnapshotSet model)"
status: planned
priority: P0
milestone: MS-0042
depends: [ISS-20c3]
created: 2026-12-21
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
