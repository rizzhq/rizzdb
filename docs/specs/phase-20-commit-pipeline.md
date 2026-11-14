# Phase 20 — Commit pipeline: group commit and three watermarks

- **Status:** Draft
- **Plan section:** [`docs/p2-plan.md#phase-20--commit-pipeline`](../p2-plan.md)
- **ADRs:** [0023](../adr/0023-group-commit-and-watermarks.md) (new); 0019 amended (two lock
  classes)
- **Size:** L

## Goal and exit criteria

1. **Group commit.** ADR 0023's pipeline is implemented: sequence stage in the commit section,
   leader-based durability outside it, ordered publish stage.
2. **Scaling.** `commit-disk` on the measurement host: W = 16 commits/s ≥ 4 × W = 1, on local
   NVMe and on pd-balanced. Also: B (8 writers paced at 1 000/s) p99 ≤ 2 ms on NVMe, and no
   single `commit()` above 100 ms in any run. This is P2 exit criterion 2.
3. **Durability modes.**
   - `Txn::set_durability(Durability::Async)` and `Engine::sync()`.
   - The default stays `Sync`.
   - The model and the crash loop distinguish them: an acknowledged `Sync` commit survives
     every crash; an `Async` one may be lost, but only together with everything after it
     (prefix loss).
4. **Correctness:**
   - the model differential;
   - the crash loop (200 seeds) with crashes between append, sync and publish;
   - loom models of the leader handoff and the publish turnstile;
   - the work bound with the new lock classes;
   - the full DoD.
5. **Fairness.** Under saturation (W = 16), `per_writer` fewest/most ≥ 0.8.
6. **WAL preallocation (measured, not required).** A variant that writes new segments
   zero-filled to their full size before use, so `sync_data` does not journal a size change.
   It is adopted if NVMe `sync_data` p50 drops by ≥ 25 % in `commit-disk` W = 1; otherwise it
   is recorded and dropped.

## Scope

**In:** exits 1–6, ADR 0023, the ADR 0019 amendment, the e-shop re-run.

**Out:**
- parallel apply;
- `O_DSYNC` or `io_uring`;
- moving DDL into the pipeline (DDL drains).

## Design

### Types

```rust
pub enum Durability { Sync, Async }        // nexdb-txn, re-exported
impl Txn<'_> { pub fn set_durability(&mut self, d: Durability); }
impl Engine { pub fn sync(&self) -> Result<Timestamp>; /* durable_ts after */ }

struct Watermarks {             // EngineInner
    assigned: AtomicU64,        // written in the commit section only
    durable: AtomicU64,
    visible: AtomicU64,         // today's visible_ts
}
struct DurabilityLeader {       // nexdb-txn, new module group.rs
    state: Mutex<LeaderState>,  // LockClass::Durability
    cv: Condvar,
}
struct PublishTurnstile {       // waits for visible == ts - 1
    m: Mutex<()>, cv: Condvar,  // LockClass::Publish
}
```

### WAL (`nexdb-log`)

The WAL gains three operations:

- **`WalWriter::append_unsynced(&Record) -> Result<()>`.** Writes the frame. On a rollover it
  calls `sync_data` on the old segment before creating the new one. It records
  `appended_through = commit_ts`.
- **`WalWriter::sync_point() -> (Timestamp, SyncHandle)`.** Called under the WAL lock: the
  appended-through timestamp and a handle that syncs the current segment's data.
- **`SyncHandle::sync_data(&self) -> Result<()>`.** Uses `VfsFile::sync_handle()`, a new `Vfs`
  method. `StdVfs` implements it with `File::try_clone`. `SimVfs` shares the file state, so a
  sync through the handle has the same crash semantics as a sync through the file.

`Durable::commit` (append and sync) stays for DDL and the tests. `Durable::append(&Record)`
validates and appends without syncing.

### Commit path (`Txn::commit`)

1. **`prepare`.** Unchanged.
2. **Sequence.** Take the `CommitLock` (FIFO). Then:
   - check poison and prune, then validate as today, with `decided = assigned`;
   - `commit_ts = assigned + 1`;
   - record the keys in the recent-change table;
   - `durable.append(record)`;
   - store `assigned = commit_ts`;
   - release the lock.

   On an append error: poison, return `CommitOutcomeUnknown`.
3. **Durability** (`Sync` only). While `durable < commit_ts`:
   - if no leader is active, become the leader:
     1. take `sync_point()` under the WAL lock (the `Durable` mutex, which is no longer the
        commit section; see below);
     2. `sync_data` with no lock held;
     3. set `durable = max(durable, through)`;
     4. clear leadership and notify all.
   - otherwise wait on the condition variable.

   On a sync error: poison, notify all, and every waiter returns `CommitOutcomeUnknown`.
4. **Publish.** Wait on the turnstile until `visible == commit_ts − 1` (or poison: then return
   `CommitOutcomeUnknown`). Then:
   - apply to the authorities (`store.apply_commit` under `Store` read), the synchronous
     representations and the commit stream, exactly today's `publish` body;
   - store `visible = commit_ts`;
   - notify the turnstile.

The `Durable` value moves out of the commit section into its own mutex (`Durable` lock, rank
just below `Commit`). The sequence stage takes it to append, the leader takes it briefly for
the sync point, and DDL and checkpoint take it as they do today, inside the drained section.

### Drain

`committer_section()` for every kind except `Commit` first takes the `CommitLock`, then waits
on the turnstile until `visible == assigned`. The commit stream, representations and
checkpoint capture therefore see the same quiescent state as today.

### Recovery

Unchanged. A WAL record past the last acknowledged commit is replayed if it is durable. That
was already possible when a crash hit between sync and publish.

### Measurement hooks

- **Anatomy:** gains the phases `Sequence`, `DurableWait` and `PublishWait`.
- **`commit-disk`:** reports the mean group size (commits per `sync_data`).

## Test plan

- **Model (`tests/model`):**
  - commit histories with random `Async` and `Sync` transactions;
  - after a simulated crash, the recovered state equals a prefix of the commit order that
    contains every acknowledged `Sync` commit.
- **Crash loop:** crash points inside append, sync and publish (`Phase` probes in the WAL and
  the turnstile); 200 seeds on LSM and on reference storage.
- **Loom:**
  - the leader handoff: two committers and one sync, with no lost wakeup and `durable` only
    rising;
  - the turnstile: three publishers in reverse arrival order publish in ts order.
- **Differential with concurrency:** the existing concurrent stress test (`commit_traced`) with
  16 writers.
- **Work bound:** the new classes are listed. The commit section's p99.9 hold on `SimVfs` is
  not above today's.
- **Measurement:** `commit-disk` and `eshop` through the gateway (exits 2, 5, 6).

## Open questions

None.

## Work items

| # | Item | Acceptance criteria | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- |
| 1 | WAL: `append_unsynced`, `sync_point`, `SyncHandle`, `Vfs::sync_handle` (Std and Sim) | Unit tests; rollover syncs the old segment; SimVfs crash semantics | Phase 19 | Pending | |
| 2 | Watermarks, `CommitLock`, sequence stage, durability leader, publish turnstile, drain | Exit 1, 4 (model, crash, loom) | 1 | Pending | |
| 3 | `Durability::Async`, `Engine::sync` | Exit 3 | 2 | Pending | |
| 4 | Measurement: `commit-disk` group size, anatomy phases; gateway runs; preallocation variant | Exit 2, 5, 6 | 2, 3 | Pending | |

## Implementation notes

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |

## Retro
