---
id: ISS-20c3
title: "Redesign RowLockTable (intent locking, upgrade safety, on-demand deadlock DFS, Loom/Shuttle) and Txn whole-state reset"
status: done
priority: P0
milestone: MS-0042
depends: []
created: 2026-12-21
adrs: [ADR-0082]
closed: 2026-12-22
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

## Behavior

1. **Multi-granularity `RowLockTable` (`crates/rizzdb-txn/src/lock_table.rs`, `ADR-0082` amendment):**
   - Table locks use the 4-mode Gray lock lattice (`IntentShared`, `IntentExclusive`, `Shared`,
     `Exclusive`) in sharded `table_shards`, and row locks use (`Shared`, `Exclusive`) in sharded
     `row_shards`. Both share one generic `Entry<M>` with `holders: HashMap<TxnId, M>` and
     `waiters: VecDeque<Waiter<M>>`.
   - `acquire_row` acquires the covering table intent (`IS` or `IX`) before acquiring the row lock;
     if the row acquire fails, times out, deadlocks, or skips, any newly acquired/upgraded table
     intent is restored to `prev_table_mode`.
   - Table escalation acquires `TableLockMode::Shared` or `TableLockMode::Exclusive` directly on
     `table_shards` (zero shard scanning, zero TOCTOU race with `acquire_row`, zero `row_waiter`
     flag or `active_table_locks` counter). Escalating a transaction that already holds any
     `Exclusive` row lock on the table upgrades to `TableLockMode::Exclusive`; requesting an
     `Exclusive` row lock while holding table `Shared` re-escalates `Shared -> Exclusive`.
   - Upgrade + cancel/timeout/close safety: `cancel_waiter` removes the queued waiter without
     touching `holders`; if concurrently granted before acquiring the shard lock, it restores
     `prev_mode` (`Some(old)` -> downgrade back to `old`; `None` -> remove from `holders`) and
     calls `grant_ready()`.
   - On-demand deadlock detection replaces the persistent `WaitGraph`: after enqueueing,
     `detect_deadlock_and_cancel` locks `table_shards[0..T]` then `row_shards[0..R]` in strict
     ascending order, verifies the waiter is still queued, runs DFS over live `(holders, waiters)`
     wait-for edges (exact dual of `grant_ready`), and if a cycle exists removes the waiter and
     runs `grant_ready()` while still holding the shard locks so at most one victim aborts.
   - `RowLockTable` uses `rizzdb_sync::sync::{Arc, AtomicBool, Condvar, Mutex, Ordering, lock}` so
     the real production code runs directly under `--cfg loom`, `--cfg shuttle`, and `std`.
2. **Whole-state `Txn` reset & savepoint undo completeness (`txn/mod.rs`, `txn/ddl.rs`, `blobs.rs`):**
   - All per-transaction mutable state (`writes`, `writes_bytes`, `total_write_bytes`, `spilled`,
     `delete_preimages`, `own_keys`, `indexes`, `key_refs`, `staged_ddl`, `savepoints`,
     `next_savepoint_gen`, `undo`, `undo_bytes`, `row_locks`, `write_mem_guard`, `staged_blobs`)
     is grouped into `TxnMutableState`.
   - `Txn::rollback_to_fresh_snapshot` exhaustively destructures `self`, replaces `self.state` with
     `TxnMutableState::new(...)` (dropping old locks, spill files, staged blobs, `delete_preimages`,
     and `write_mem_guard` in one step), allocates a fresh `TxnId`, and re-pins at `visible_ts`.
   - `StagedBlobs` records `torn_error: Option<(FileId, Error)>` and `rollback_to` clears it when
     the torn `.blb` file is among the post-mark dropped files.
   - `DdlUndoMark` captures and restores `staged_seq_overrides` on savepoint rollback.
   - `Txn::missing_index_row` returns `Err(Error::StorageCorrupted { .. })` instead of panicking.

## Tests

- `crates/rizzdb-txn/src/lock_table_loom.rs` (`--cfg loom`):
  1. `loom_intent_table_escalation_mutual_exclusion`
  2. `loom_table_shared_vs_row_exclusive_mutual_exclusion`
  3. `loom_upgrade_cancel_preserves_shared_lock`
  4. `loom_concurrent_deadlock_detection_breaks_cycle`
- `crates/rizzdb-txn/src/shuttle_tests.rs` (`--cfg shuttle`):
  5. `shuttle_row_lock_table_escalation_upgrades_timeouts_and_savepoints` (4 threads over
     `EngineInner` with `max_row_locks_per_transaction = 2`, `Wait`/`NoWait`/`SkipLocked`,
     upgrades, `SimClock` `lock_timeout`, cancel, and `SAVEPOINT` + `DELETE`).
- `crates/rizzdb-txn/tests/fast/row_locks.rs` & `transactional_ddl.rs` & `out_of_row_blobs.rs`:
  6. 8-session single-row hot contention (`TXN-spurious-deadlock` schedule) with 0 spurious `40P01`.
  7. First-statement lock-wait retry with bitmap index (`TXN-stale-delete-preimage` schedule):
     `delete_preimages` and `write_mem_guard` are cleared and `TxnId` changes; bitmap scan matches
     table scan after commit.
  8. Shared-escalated table re-escalates to Exclusive on subsequent `Exclusive` row lock, and
     mixed `Exclusive`+`Shared` row locks escalate to table `Exclusive` without losing exclusivity.
  9. Upgrade timeout/cancel preserves pre-existing `Shared` lock.
  10. `StagedBlobs::rollback_to` clears post-mark `torn_error`; `DdlUndoMark` restores
      `staged_seq_overrides` on savepoint rollback; `missing_index_row` returns `StorageCorrupted`
      without panicking.

## Outcome

- Redesigned `RowLockTable` (`crates/rizzdb-txn/src/lock_table.rs`, `ADR-0082` amended):
  - Multi-granularity `IS`/`IX`/`S`/`X` table locks in `table_shards` acquired before row locks in
    `row_shards`, eliminating the `acquire_row` vs `acquire_table` TOCTOU race, shard scanning,
    `row_waiter` flag, and `active_table_locks` counter leaks.
  - Fixed `Shared`-escalated table re-escalation to `Exclusive`, prevented downgrading mixed
    `Exclusive`+`Shared` rows on escalation, preserved `row_changed_after` version checking for
    escalated table locks, and re-checked pin liveness after lock waits.
  - Separated granted `holders` from queued `waiters` in generic `LockEntry<M>` so canceling or
    timing out an upgrade never drops a pre-existing weaker lock (and reverts concurrent grants
    atomically under the shard lock).
  - Replaced the persistent `WaitGraph` with on-demand live deadlock DFS over all shards in strict
    ascending lock order (`table_shards[0..T] < row_shards[0..R] < WaiterNode::state`), removing
    the victim waiter before releasing the shard locks so at most one victim aborts per cycle and
    stale-edge `40P01` deadlocks are impossible.
- Grouped all 16 per-transaction mutable fields into `TxnMutableState` and updated
  `Txn::rollback_to_fresh_snapshot` to exhaustively destructure `Txn`, replace `self.state` in one
  step (releasing old locks, spill/blob files, `write_mem_guard`, and `delete_preimages`), and
  allocate a fresh `TxnId`.
- Fixed `StagedBlobs::rollback_to` (`torn_errors: Vec<(FileId, Error)>`), fixed `DdlUndoMark`
  (`removed_seq_overrides` restoring only removed sequence keys without clobbering unrelated
  sequences), and degraded `Txn::missing_index_row` from panic to `Error::StorageCorrupted`.
- Verified with fresh-agent concurrency review (all 8 findings — 2 HIGH, 4 MEDIUM, 2 LOW — fixed
  and regression tested), 5 exhaustive Loom models (`lock_table_loom.rs`, 4,484 interleavings),
  4-thread Shuttle test (`shuttle_tests.rs`), 14 targeted fast tests (incl. 8-session single-row
  contention with 0 spurious `40P01`), and full `scripts/check-closeout.py --pre-push`.
- Friction / suggestions: logged 1 entry in `docs/suggestions.md` (cloud VM `/tmp` `fsync` stalls
  pushed unrelated `StdVfs` tests past the 5s `[profile.ci]` timeout during `--pre-push`).


