---
id: ISS-zmk2
title: "ADR: row locks for FOR UPDATE and FOR SHARE"
status: done
priority: P2
milestone: MS-0036
depends: []
created: 2026-12-15
adrs: [ADR-0082]
closed: 2026-12-15
---

# ISS-zmk2 — ADR: row locks for FOR UPDATE and FOR SHARE

## Goal

The engine has no row locks, so `SELECT ... FOR UPDATE` is unavailable and contention on one row ends in a serialization error. Write the ADR for a lock table in the transaction layer: lock modes, waiting and timeout, deadlock handling, interaction with first-committer-wins ([target architecture](../target-architecture.md) section 4).

## Outcome

ADR-0082 fixes row locks for MS-0039:

- **Surface:** `FOR UPDATE`, `FOR NO KEY UPDATE`, `FOR SHARE`, `FOR KEY SHARE`, `OF`, `NOWAIT`,
  `SKIP LOCKED`, `lock_timeout`; two modes, `Exclusive` and `Shared`.
- **Lock table:** in memory in `rizzdb-txn`, keyed by table and row id, FIFO waiters, held to
  transaction end, not logged. `UPDATE` and `DELETE` take `Exclusive` before writing.
- **After a wait:** first-committer-wins stays the authority. A transaction whose snapshot no
  earlier statement used takes a new snapshot and re-runs the statement; any other fails with
  40001.
- **Deadlocks:** wait-for graph at enqueue, the requester fails with 40P01; `lock_timeout` and
  `NOWAIT` return 55P03.
- **Bounds:** locks are charged to the transaction; above a cap they escalate to a table-level
  entry.

`docs/postgresql-compatibility.md` lists locking reads as a non-goal rejected with `0A000`; the
parser rejects them with `42601`. The row is corrected with the milestone's document update.
