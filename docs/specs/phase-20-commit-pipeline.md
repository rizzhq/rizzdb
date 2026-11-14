# Phase 20 — Commit pipeline: group commit and three watermarks

- **Status:** Approved (2026-11-14, by agent judgment after two agent review rounds (12 + 7
  findings, 2 + 2 blocking; round 1 led to a redesign of the publish step); [P2 decision log](../p2-decision-log.md) row 10)
- **Plan section:** [`docs/p2-plan.md#phase-20--commit-pipeline`](../p2-plan.md)
- **ADRs:** [0023](../adr/0023-group-commit-and-watermarks.md) (new); 0019 amended (two lock
  classes)
- **Size:** L

## Goal and exit criteria

1. **Group commit.** ADR 0023's pipeline is implemented:
   - a sequence step in the section;
   - leader-based durability outside it;
   - flat-combining publication in `commit_ts` order;
   - draining section acquisition for every other holder;
   - torn-group recovery in the last WAL segment.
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
5. **Fairness (measured).** `per_writer` fewest/most under saturation is reported. It is not
   gated: the section stays a `std::sync::Mutex` (ADR 0023 decision 7).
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
pub enum Durability { Sync, Async }              // nexdb-txn, re-exported
impl Txn<'_> { pub fn set_durability(&mut self, d: Durability); }
impl Engine { pub fn sync(&self) -> Result<Timestamp>; }   // durable_ts after the sync

// EngineInner
assigned_ts: AtomicU64,          // written in the section only
durable_ts: AtomicU64,           // monotonic; frozen after a sync failure
visible_ts: AtomicU64,           // unchanged meaning
leader: DurabilityLeader,        // Mutex<LeaderState> (LockClass::Durability) + Condvar

// CommitSection gains
queue: VecDeque<Pending>,        // struct Pending { record, prevs, durability }
```

### WAL (`nexdb-log`)

- **`WalWriter::append_unsynced(&Record)`:** writes the frame. A rollover first calls
  `sync_data` on the old segment, then creates the new one.
- **`WalWriter::sync_point() -> (Timestamp, SyncHandle)`:** the appended-through timestamp and
  a handle syncing the current segment.
- **`VfsFile::sync_handle() -> Box<dyn SyncHandle>`:** `StdVfs` implements it with
  `File::try_clone`. `SimVfs` gives a handle on the same file state, so its crash semantics
  are those of the file's own sync.
- **`SyncHandle::sync_data(&self)`:** a failure sets the writer's permanent failure flag. The
  flag is shared between handle and writer, and every later append or sync point returns
  `CommitOutcomeUnknown`.
- **`Durable::append(&Record)`:** validates the record (meta rules and size) and appends it
  unsynced. `Durable::commit` (append and sync) remains for DDL and the tests.
- **WAL format 3:** frames carry `synced_through`. The reader accepts a tear only under
  decision 5's condition; `RecoveryReport::lost_after_tear` counts the frames dropped. The
  segment is truncated at the tear and synced before the first new commit.
- **`WalWriter::publish_sync_point`:** after each append, `(appended_through, Arc<SyncHandle>)`
  goes into the leaf cell the leader reads.

### Commit path (`Txn::commit`)

1. **`prepare`:** unchanged.
2. **Sequence** (non-draining section).
   - Check poison, then prune and validate as today, against `assigned_ts`. The debug
     cross-check skips conflicts newer than the `visible_ts` it loaded.
   - `durable.append(record)`, with `commit_ts = assigned + 1`. On `TransactionTooLarge`,
     return it with nothing changed. On any other error, poison and return
     `CommitOutcomeUnknown`.
   - Record the keys, set `assigned = commit_ts`, push `Pending`, release.
3. **Wait** while `visible < commit_ts`:
   - `lowest_pending_sync` (an atomic, written in the section) gives the queue's oldest
     non-durable `Sync` timestamp. If it is above `durable`, run the durability step: become
     the leader (drop-guarded), or wait on the condition variable until `durable` rises or
     the engine is poisoned.
   - Take the non-draining section and publish while the head is publishable, then release.
   - Re-check poison on every iteration. On poison, or on a poisoned mutex, return
     `CommitOutcomeUnknown` if this commit is not visible.
4. **Return** `Ok(commit_ts)`.

### Draining acquisition

- **`commit_section()`:** the function behind `committer_section`, `maintenance_section` and
  `install_section` drains after taking the mutex, then returns the guard. Draining means:
  - if `durable < assigned`, sync to `assigned` itself (sync point, `sync_data`,
    `fetch_max`);
  - publish the whole queue.
- **`sequence_section()`:** the non-draining variant. It skips the maintenance priority gate
  and is used by steps 2 and 3, and by the test-only getters `wal_sync_stats`,
  `conflict_table_len` and `subscription_count`.

The spec's implementation notes list every caller, checked against the lib.rs map of Phase 19.

### Recovery

The torn-group rule (above). Otherwise unchanged.

### Measurement hooks

- **Anatomy:** gains the phases `Sequence`, `DurableWait` and `Publish`.
- **`commit-disk`:** reports the mean group size (commits per `sync_data`) and `per_writer`.

## Test plan

- **Model (`tests/model`):**
  - commit histories with random `Async` and `Sync` transactions;
  - after a simulated crash, the recovered state equals a prefix of the commit order that
    contains every acknowledged `Sync` commit.
- **Crash loop:**
  - crash points inside append, sync and publish, and with several unsynced frames;
  - after such a crash, the database opens with a prefix (torn group), never `WalCorrupted`;
  - an Async commit, then a checkpoint, then a crash before any sync: the database opens;
  - 200 seeds on LSM and on reference storage.
- **WAL unit tests:**
  - torn group: frame N + 1 torn and N + 2 valid in the last segment gives a prefix ending at
    N, with `lost_after_tear = 1`;
  - the same pattern in an earlier segment is corruption;
  - after a sync failure, no later sync raises `durable`.
- **Loom:**
  - the leader handoff: two committers and one sync, with no lost wakeup and `durable` only
    rising;
  - flat combining: three committers with mixed durability publish in ts order whoever holds
    the section.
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
| 2 | Watermarks, sequence step, durability leader, flat-combining publish, draining acquisition, torn-group recovery | Exit 1, 4 (model, crash, loom) | 1 | Pending | |
| 3 | `Durability::Async`, `Engine::sync` | Exit 3 | 2 | Pending | |
| 4 | Measurement: `commit-disk` group size, anatomy phases; gateway runs; preallocation variant | Exit 2, 5, 6 | 2, 3 | Pending | |

## Implementation notes

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent review | 1 Drain missed most section holders | Drain in the acquisition function; non-draining variant only for sequence and publish |
| spec | agent review | 2 Publish state without an owner | Flat combining under the one section; all state stays there (ADR 0023 decision 2) |
| spec | agent review | 3 Recovery refuses a torn group | Torn-group rule in the last segment; tests (decision 5) |
| spec | agent review | 4 Sync failure does not freeze `durable_ts` | Permanent WAL failure flag shared with the sync handle |
| spec | agent review | 5 Keys recorded before an append that can fail | Validate and append first, then record and advance |
| spec | agent review | 6 Debug cross-check on in-flight commits | Skips conflicts newer than the loaded `visible_ts`; trace returns both watermarks |
| spec | agent review | 7 Poison liveness | Every wait loop re-checks poison; poisoning wakes all |
| spec | agent review | 8 FIFO lock vs maintenance priority | FIFO dropped; std mutex kept; fairness measured (exit 5) |
| spec | agent review | 9 `commit_ts == visible_ts + 1` assumptions | Listed; `DurableMeta.visible_ts` documented as appended-through |
| spec | agent review | 10 Lock order details | Decision 8 |
| spec | agent review | 11 Async semantics | `commit()` waits for visibility; crash semantics stated |
| spec | agent review | 12 Write-stall bound loosens | Accepted and measured (ADR consequences) |
| spec | agent review 2 | 1 Leader needs the commit mutex for the sync point; deadlock with a drainer | Sync-point leaf cell published by the sequence step; drainers sync themselves |
| spec | agent review 2 | 2 Async plus checkpoint covers an undurable timestamp | Drain syncs to `assigned` whenever `durable < assigned`; rule stated; crash-loop case |
| spec | agent review 2 | 3 Torn-group rule accepts bit rot in synced frames | WAL format 3 with `synced_through`; tear accepted only for never-durable frames |
| spec | agent review 2 | 4 Stale frames after a tear | Truncate at the tear and sync before new commits |
| spec | agent review 2 | 5 Leader panic | Drop guard: clear, poison, wake |
| spec | agent review 2 | 6 Outcome mapping; queue head outside the section | `CommitOutcomeUnknown` after sequencing; `lowest_pending_sync` atomic |
| spec | agent review 2 | 7 Async latency, rollover cost, priority gate, test getters | ADR text; rollover counted; non-draining variant skips the gate and serves the getters |

## Retro
