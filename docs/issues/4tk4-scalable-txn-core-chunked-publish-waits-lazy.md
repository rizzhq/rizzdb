---
id: ISS-4tk4
title: "Scalable txn-core chunked-publish waits, lazy WaitGraph, and spill CRC bounds"
status: planned
priority: P1
milestone: MS-0045
depends: [ISS-6tzv]
created: 2026-12-23
---

# ISS-4tk4 — Scalable txn-core chunked-publish waits, lazy WaitGraph, and spill CRC bounds

## Goal

Eliminate the remaining concurrency, deadlock-detection, and spill-integrity bottlenecks in
`txn-core` (and `IndexSpillFile` in `storage`):

1. **Chunked-publish visibility & leader drain** (Pebble `refs/pebble/commit.go` pattern): wait on
   `wait_chunked_publish_done()` in `EngineInner::await_visible` and leader-drain newly publishable
   ordinary commits at the end of `publish_chunked_unlocked` before `notify_all()`.
2. **Lazy-registered `WaitGraph`**: replace `RowLockTable`'s 80-shard stop-the-world deadlock scan
   with a lazy-registered `WaitGraph` (lock rank `shard < wait_graph`, 1-bit `in_wait_graph` flag)
   triggered after `deadlock_timeout` on the `Clock` seam (`Duration::ZERO` under `#[cfg(loom)]` —
   zero background threads, zero multi-shard locks, 100% Loom/Shuttle/`SimClock` deterministic).
3. **`Txn::lock_row` & `ConflictTable`**: route `Txn::lock_row` through `sequence_section()` +
   `assigned_ts` with `SkipLocked` cleanup; replace `ConflictTable::find_chunked_conflict`'s full
   `rows`/`keys` scan with a `self.by_ts.iter().rev().take_while(|(ts, _)| *ts > read_ts)` suffix
   scan.
4. **Spill CRC-32C framing & auxiliary bounds**: add CRC-32C framing to chunked spill files
   (`SpillRun`, `KeySpillRun`, `IdSpillBuffer`, `RowSpillBuffer`, `IndexSpillFile`) and bound
   spilled-txn auxiliary state (`TxnIndexes`, `key_refs`, `delete_preimages`, subscription batches).
5. **Concurrency verification**: add Shuttle/Loom tests covering chunked-publish committer
   interleaving and lazy `WaitGraph` deadlock detection.

## Done when

- `await_visible` waits cleanly for chunked publish and `publish_chunked_unlocked` drains ready
  ordinary commits before `notify_all()`.
- `RowLockTable` uses lazy `WaitGraph` with zero multi-shard lock acquisition and passes Loom +
  `SimClock` deadlock tests.
- All chunked spill files validate CRC-32C frames on read, spilled-txn auxiliary state is bounded,
  and `ConflictTable::find_chunked_conflict` uses the `by_ts` suffix scan.
