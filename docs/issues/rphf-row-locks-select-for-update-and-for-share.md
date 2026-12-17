---
id: ISS-rphf
title: "Row locks: SELECT FOR UPDATE and FOR SHARE"
status: done
priority: P1
milestone: MS-0039
depends: []
adrs: [ADR-0082]
created: 2026-12-15
closed: 2026-12-17
---

# ISS-rphf — Row locks: SELECT FOR UPDATE and FOR SHARE

## Goal

Implement the row-lock ADR in the transaction layer and the SQL surface, verified against PostgreSQL with the Hermitage, Elle and `pg_isolation` suites.

## Outcome

Implemented `ADR-0082` row locks across the transaction layer, SQL frontend/executor, pgwire server, and isolation test harnesses:

- **`rizzdb-core` & `rizzdb-server/src/wire.rs`**: Added `LockMode::{Shared, Exclusive}`, `LockWait::{Wait, NoWait, SkipLocked}`, `LockOutcome::{Acquired, Skipped}`, `Error::LockNotAvailable` (SQLSTATE `55P03`), and `Error::DeadlockDetected` (SQLSTATE `40P01`).
- **`rizzdb-txn`**: Implemented sharded in-memory `RowLockTable` (`crates/rizzdb-txn/src/lock_table.rs`) with FIFO waiter queues, `Shared`/`Exclusive` compatibility and lock upgrades, immediate wait-for-graph cycle detection (`40P01`), `lock_timeout` on the `Clock` seam (`55P03`) plus query cancellation wakeup, memory accounting, and per-table escalation past `EngineConfig::max_row_locks_per_transaction` (default `64_000`). Integrated `Txn::lock_row`, `Txn::set_lock_timeout`, `Txn::rollback_to_fresh_snapshot`, automatic `Exclusive` locking in `UPDATE`/`DELETE`, post-acquire version checks (`WriteConflict` `40001` or `SkipLocked`), savepoint lock retention, read-only rejection (`25006`), and lock release after publish or rollback.
- **`rizzdb-sql`, `rizzdb-exec`, `rizzdb-query`, `rizzdb-server`**: Parsed and bound `SELECT ... FOR UPDATE | FOR NO KEY UPDATE | FOR SHARE | FOR KEY SHARE [OF table, ...] [NOWAIT | SKIP LOCKED]`, executed row locking in `SelectPlan::run_locking` (after filter/sort and before `OFFSET`/`LIMIT`), added `SET`/`SHOW`/`RESET lock_timeout` GUC, and wired bounded first-statement / autocommit snapshot-refresh retry after lock waits.
- **Verification**: Added 5 engine tests in `crates/rizzdb-txn/tests/fast/row_locks.rs`, 3 end-to-end pgwire tests in `crates/rizzdb-server/tests/suite/row_locks.rs`, blocking-step support in `scripts/pg_isolation_runner.py`, `FOR UPDATE` coverage in `scripts/hermitage_elle.py`, and `tests/pg_isolation/for-update-locks.spec` (`# @pg_compare` against live PostgreSQL in CI `compat-smoke`).

