---
id: ISS-20c3
title: "Redesign RowLockTable (intent locking, upgrade safety, on-demand deadlock DFS, Loom/Shuttle) and Txn whole-state reset"
status: planned
priority: P0
milestone: MS-0042
depends: []
created: 2026-12-21
---

# ISS-20c3 — Redesign RowLockTable (intent locking, upgrade safety, on-demand deadlock DFS, Loom/Shuttle) and Txn whole-state reset

## Goal

Addresses findings 5 (`TXN-stale-delete-preimage`), 9 (`TXN-spurious-deadlock`), and 27
(lock-table defects) of the [2026-12-21 review](../reviews/2026-12-21-claude.md) together with the
P0 mutual-exclusion, lock-loss, and stale-state defects found in our codebase audit:

1. **Multi-granularity intent locking (`IS`/`IX`) in `RowLockTable` (InnoDB & PG pattern):**
   Inspired by `refs/mysql/storage/innobase/lock/lock0lock.cc:1619-1622` and
   `refs/postgres/src/backend/storage/lmgr/README:70-76`, acquire table intent locks (`IS`/`IX`)
   before row locks so table `S`/`X` escalation conflicts directly on the table entry — eliminating
   the `acquire_row` vs `acquire_table` TOCTOU mutual-exclusion race and the `grant_ready`
   `!w.row_waiter` mutual-exclusion violation without a global lock across shards. Also fix
   Shared-escalated table re-escalation to `Exclusive` and `active_table_locks` counter leaks.
2. **Upgrade + cancel/timeout safety (PG & InnoDB pattern):**
   Inspired by `refs/postgres/src/backend/storage/lmgr/lock.c:2077-2120`, `proc.c:821-882`, and
   `refs/mysql/storage/innobase/lock/lock0lock.cc:5727-5741`, separate `granted_modes` from
   `wait_queue` requests so canceling/timing out a `Shared -> Exclusive` upgrade never deletes the
   pre-existing `Shared` lock (and handles concurrent grant atomically under the same mutex).
3. **Replace persistent `WaitGraph` with on-demand deadlock DFS (PG `deadlock.c` pattern):**
   Inspired by `refs/postgres/src/backend/storage/lmgr/deadlock.c:470-635`, remove the eagerly
   maintained `WaitGraph` edge map and compute wait-for cycles on demand directly from live
   `(holders, wait_queue)` entries (locking shards in deterministic order). Stale edges and
   spurious `40P01` deadlocks under contention, retry, or savepoint timeout become structurally
   impossible.
4. **Constructor-style whole-state `Txn` reset & savepoint undo completeness:**
   Group all per-transaction mutable state into a sub-struct replaced in one step on
   `rollback_to_fresh_snapshot` (clearing `delete_preimages`, `write_mem_guard`, and allocating a
   fresh `TxnId`), fix `StagedBlobs::rollback_to` to clear rolled-back `torn_error`, fix
   `DdlUndoMark` to capture/restore `staged_seq_overrides`, and degrade an index entry pointing at
   an invisible row (`missing_index_row`, `txn/mod.rs:1450`) to reported `StorageCorrupted` instead
   of panicking the connection thread.
5. **Dedicated Loom & Shuttle concurrency suites for `RowLockTable`:**
   Add `crates/rizzdb-txn/src/lock_table_loom.rs` (exhaustive 2–3 thread models for intent/table
   escalation, upgrade + cancel/timeout, and deadlock detection) and a 4-thread Shuttle test over
   `EngineInner` with `max_row_locks_per_transaction = 2` exercising `Wait`/`NoWait`/`SkipLocked`,
   upgrades, `SimClock` `lock_timeout`, cancel, and `SAVEPOINT` + `DELETE`.

Reproducers: [`TXN-stale-delete-preimage.py`](../reviews/2026-12-21-claude/TXN-stale-delete-preimage.py),
[`TXN-spurious-deadlock.py`](../reviews/2026-12-21-claude/TXN-spurious-deadlock.py).

When this closes: both reproducers pass (0 spurious `40P01` at 8 sessions on a single row),
`RowLockTable` Loom and Shuttle models pass cleanly, and whole-state `Txn` reset makes stale
per-field retry bugs impossible by construction.
