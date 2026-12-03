# Phase 20 — Commit pipeline: group commit and three watermarks

- **Status:** Done (2026-11-15; results in [phase-20-results.md](../experiments/phase-20-results.md); code reviews of items 1–3 and of the item 4 fixes in the Review log). Approved (2026-11-14, by agent judgment after two agent review rounds (12 + 7
  findings, 2 + 2 blocking; round 1 led to a redesign of the publish step); [P2 decision log](../p2-decision-log.md) row 10)
- **Plan section:** [`docs/p2-plan.md#phase-20--commit-pipeline`](../p2-plan.md)
- **ADRs:** [0023](../../adr/0023-group-commit-and-watermarks.md) (new); 0019 amended (two lock
  classes)
- **Size:** L

## Goal and exit criteria

1. **Group commit.** ADR-0023's pipeline is implemented:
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
   gated: the section stays a `std::sync::Mutex` (ADR-0023 decision 7).
6. **WAL preallocation (measured, not required).** A variant that writes new segments
   zero-filled to their full size before use, so `sync_data` does not journal a size change.
   It is adopted if NVMe `sync_data` p50 drops by ≥ 25 % in `commit-disk` W = 1; otherwise it
   is recorded and dropped.

## Scope

**In:** exits 1–6, ADR-0023, the ADR-0019 amendment, the e-shop re-run.

**Out:**
- parallel apply;
- `O_DSYNC` or `io_uring`;
- moving DDL into the pipeline (DDL drains).

## Design

### Types

```rust
pub enum Durability { Sync, Async }              // rizzdb-txn, re-exported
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

### WAL (`rizzdb-log`)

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
| 1 | WAL: `append_unsynced`, `sync_point`, `SyncHandle`, `Vfs::sync_handle` (Std and Sim) | Unit tests; rollover syncs the old segment; SimVfs crash semantics | Phase 19 | Reviewed | `b53240c` (WAL format 3 and the torn-group rule included) |
| 2 | Watermarks, sequence step, durability leader, flat-combining publish, draining acquisition, torn-group recovery | Exit 1, 4 (model, crash, loom) | 1 | Reviewed | `7df28e1` |
| 3 | `Durability::Async`, `Engine::sync` | Exit 3 | 2 | Reviewed | `7e1f688`..this docs commit |
| 4 | Measurement: `commit-disk` group size, anatomy phases; gateway runs; preallocation variant | Exit 2, 5, 6 | 2, 3 | Reviewed | `8b33d43`, `fe31f7e`; runs `p20-commit-2..4`; results commit |

## Implementation notes

Items 1–3 (2026-11-15, agent). Decisions taken where the spec left room, and deviations, each
with the conservative option chosen:

1. **Sync point type.** `WalWriter::sync_point()` returns a `SyncPoint` (cheap clone: the
   appended-through timestamp, the current segment's `Arc<dyn SyncHandle>` and the writer's
   shared state) instead of a `(Timestamp, SyncHandle)` pair; `SyncPoint::sync()` syncs and
   raises the WAL's synced-through timestamp. The segment's handle is opened once per segment
   (`VfsFile::sync_handle`, `Result` because `File::try_clone` can fail), not per sync.
2. **Failure flag.** A failed write or sync sets the shared flag; `append`, `append_unsynced`,
   `sync_point` and `SyncPoint::sync` then return `CommitOutcomeUnknown` (the spec's rule; the
   old writer returned `Poisoned` for a second append). A sync that succeeds concurrently with
   another's failure does not raise `synced_through` either. `Durable::append`/`commit` keep
   returning `Poisoned` when called after a failure.
3. **WAL format 3.** The header layout is format 2's (format byte 3); a frame is
   `len | crc | synced_through | payload`, the CRC covering `salt ‖ len ‖ synced_through ‖
   payload`; record payloads stay record format 2. A format 2 segment that must be read is
   refused with `Unsupported` ("WAL format 2"), as format 1 is (decision D2). The torn-group
   rule additionally requires every valid frame after the tear to hold a record **above
   N + 1**: a valid frame repeating the torn timestamp is garbage before a frame, not a tear
   (corruption, as before). `SimVfs` sync handles count as operations (halts, faults).
4. **Truncation at the tear.** The `Vfs` has no truncate. "The existing truncation path" is
   used as it is: a torn tail (`torn_tail`, now also set for an accepted torn group) makes the
   re-persist mandatory, which installs a manifest at N, so the torn segment is covered and
   never read again; `recovery::finish` removes `wal-<N+1>` if it exists and creates the fresh
   segment there. Stale frames after the tear thus never share a read segment with reused
   timestamps (`torn_group_recovers_a_prefix_and_new_commits_follow`).
5. **Maintenance priority gate.** The spec has the sequence step skip the gate; ADR-0023
   decision 7 keeps it, and `committers_yield_to_a_waiting_install_within_the_bound` tests it.
   Kept for the sequence step (`txn_section`: gate, then the non-draining acquisition), skipped
   by the publish step and the test getters (`sequence_section`).
6. **Drain when nothing is queued.** The drain syncs whenever `durable_ts < assigned_ts`, also
   when every queued commit was `Async` and already published (the rule "nothing persisted
   covers a timestamp above `durable_ts`"). It returns no guard (callers report `Poisoned`)
   when the engine is poisoned with commits in flight or not durable; a poisoned engine that is
   quiescent drains as before.
7. **LSM flushes after an `Async` commit** (found by the async crash loop): an LSM apply that
   fills the memtable freezes it at the commit's timestamp during the publish, outside any
   drained section, and its flush installs that timestamp as the table's `replay_from`, above
   `durable_ts` for an `Async` commit. A flush therefore makes its memtable's `freeze_ts`
   durable before it starts (`LsmEnv::durable`, `Engine::sync` of the owning engine, set when
   the engine starts; recovery's spills need none).
8. **Anatomy.** `CommitPhase` gains `Sequence` (the sequence hold's rest after the
   recent-change table), `Publish` (a publish hold's rest) and `DurableWait` (a leader's sync,
   outside every hold: only its window maximum). `commit-disk` reports `group_size` (commits
   per WAL `sync_data`) next to `per_writer`.
9. **Model test.** The prefix-after-crash check runs in `rizzdb-txn` `tests/differential.rs`
   (`async_and_sync_histories_recover_to_a_prefix`) against the `tests/model` oracle (the model
   crate has no engine); `EngineTarget::async_ratio` makes commits `Async`.
10. **`commit_traced`** returns `CommitTrace { assigned, visible }`; the stress test sequences
    a commit at `assigned` (it was validated against every commit up to it, in-flight ones
    included).
11. **Lock class.** One new class, `LockClass::Durability` (rank `LEAF`), as ADR-0023 decision
    8 says; the sync-point cell is the leader state's `point` field (one mutex), so the
    "two lock classes" of the spec header are `Commit` (unchanged) and `Durability`.
12. **Crash loop.** `crash_loop_durability(…, async_ratio)` and `rizzdb-experiment crash
    --async-percent P`; the driver's `Ok(None)` (a net-empty write set, reached by the new
    seeds) is no longer `unreachable!`, and a checkpoint failing with `Poisoned` after the halt
    (its drain's sync) ends the run like `Io`. The pinned LSM seed moved to 374.

13. **Code review fixes (`Work-Item: phase-20/review`).** (a) The residual bit-rot window of
    the final synced group is stated in ADR-0023's amendment; recovery already never reuses
    the recovered segment (its fresh segment), and `Engine` drop now drains (syncing everything
    assigned) and seals the WAL (`WalWriter::seal`: sync, then a new empty segment), so after
    a clean close the last group is in a segment that admits no tear. A marker record was not
    needed. (b) The synced-through value rises right after `sync_data` returns, before any
    bookkeeping. (c) All syncs of a WAL hold one mutex (`WalShared::sync_lock`, a log-crate
    leaf held across `sync_data`, the failure flag and the raise; a covered sync is skipped
    under it). (d) The loss is surfaced in the open result (`RecoveryReport::lost_after_tear`,
    `torn_tail`; the engine has no logging facility); **no strict mode** refusing such a
    recovery (decision: the loss is reported, the database opens). (e) An `Async` commit runs
    the durability step only if the oldest pending `Sync` commit is at or before it. (f) A
    WAL failed before the append (nothing written) returns `Poisoned`, also from
    `WalWriter::append_unsynced`, which overrides note 2 for appends; `CommitOutcomeUnknown`
    only once a record may be in the WAL. (g) Leader looping for W = 2 (optional) was not
    done: W = 2 commits alternate, so a second sync by the same leader covers one commit, as a
    handoff does; it would raise the first commit's latency without adding grouping (item 4
    measures). (h) Test adjustments: the reference crash loop's pinned seed moved from 6 to 23
    (op counts); `lsm_checkpoint_wal`'s orphan check accepts orphans the reopen reports as kept:
    after a sealed close the reopen replays nothing, so it no longer extends the lease, the
    incidental manifest write that used to delete them.

### Verification (items 1–3)

- **Async crash campaign** (`release-checked`, `rizzdb-experiment crash --rows 300
  --iterations 3 --async-percent 50|90`, seeds 0–199 per storage and ratio: 800 loops, 2 400
  recoveries): no failure. Reference: 116 torn groups recovered, 649 recoveries below the last
  acknowledged commit (`Async` loss), 25 at `A + 1`; LSM: 22 torn groups, 414 with `Async`
  loss, 3 at `A + 1`. The CI tests run 40 (reference) and 8 (LSM) seeds in debug builds;
  `RIZZDB_CRASH_SEEDS=200` runs the campaign's size.
- **Model differential** (`async_and_sync_histories_recover_to_a_prefix`, 300 histories, half
  the commits `Async`): about half of the recoveries lose acknowledged `Async` commits, every
  one lands on a prefix holding every acknowledged `Sync` commit.
- **Loom**: leader handoff (two committers and an `Engine::sync` caller), flat combining
  (Sync, Async, Sync), failed sync wakes every waiter.
- **Local `commit-disk` sanity run** (developer VM, ext4 on virtio, not authoritative; item 4
  measures on the gateway hosts): W = 1 5 056 commits/s (group size 1.0), W = 16 17 264
  commits/s (group size 7.4, `per_writer` 21 564–21 643), B p99 1.66 ms; `commit()` maximum
  24 ms.

### Item 4, code part (2026-11-15, agent; the GCP runs are the coordinator's)

1. **WAL preallocation** (`DurableConfig::preallocate`, default off, through
   `EngineConfig::durable`; `commit-disk --preallocate`, `crash --preallocate`): every new
   segment is created by `Vfs::create_preallocated` (a new `Vfs` method; the default makes a
   plain file) zero-filled to `segment_size` (`StdVfs` writes the zeros with `pwrite`, not a
   sparse `set_len`, and appends then overwrite from offset 0; `SimVfs` rule 11: the zeros, then
   copy-on-write overwrites, a failed sync loses everything written since the last one), then
   the header is written and the file and the directory are synced. **Reader:** bytes that are
   all zero from a frame position to the segment's end are the end of the log in every segment,
   neither a tear nor corruption (a non-last segment that lost frames still fails density at
   the next segment's name); a torn group inside the zeros follows decision 5 as before. A plain
   zero tail (e.g. bytes zeroed by a failed sync) now also reads as a clean end (`torn_tail`
   false; it was a torn tail). `recovery::finish` takes the flag for its fresh segment; the
   recovery's replay-bytes estimate counts preallocated sizes.
2. **`commit-disk`:** `group_size` (commits per `sync_data`) and `per_writer` per run;
   `fsync_share` and the Phase 10 decision rule are removed, `outcome` checks exit 2 (W = 16 ≥
   4 × W = 1, B p99 ≤ 2 ms, no commit ≥ 100 ms).
3. **`scripts/bench/gce-startup.sh` `suite_commit`:** fio on both disks; per disk
   `commit-disk-<d>` and `commit-disk-prealloc-<d>` (with the fio gate flag); `eshop-nvme`;
   `eshop-paced-nvme` at half its rate.
4. **Verification:** WAL and `StdVfs` preallocation unit tests; the async crash loops with
   preallocation in CI (20 reference, 4 LSM seeds); a `release-checked` campaign with
   preallocation (`--rows 300 --iterations 3`, async 0 % and 50 %, seeds 0–99, both storages:
   400 loops, 1 200 recoveries, no failure; 23 torn groups, 82 recoveries at `A + 1`).
5. **Commit-section holds on `SimVfs`** (Test plan, "Work bound"; `rizzdb-experiment latency
   --seconds 60`, release, this developer VM, one run each; hold quantiles are log2-bucket upper
   bounds), before Phase 20 (`5948f4d`) vs after (item 4 commit):

   | Storage | Holds | p50 | p99 | p99.9 | max | `commit()` p50 / p99 / p99.9 |
   | --- | --- | --- | --- | --- | --- | --- |
   | reference, before | 60 453 | 64 µs | 1.02 ms | 2.05 ms | 5.7 ms | 52 µs / 1.03 ms / 1.56 ms |
   | reference, after | 121 712 | 32 µs | 0.51 ms | 1.02 ms | 7.2 ms | 56 µs / 0.96 ms / 1.45 ms |
   | LSM, before | 60 451 | 64 µs | 1.02 ms | 2.05 ms | 25.3 ms | 49 µs / 0.89 ms / 2.28 ms |
   | LSM, after | 120 350 | 32 µs | 1.02 ms | 2.05 ms | 7.6 ms | 58 µs / 1.11 ms / 2.02 ms |

   Each commit now takes the section twice (sequence, publish), so holds double and halve. The
   p99.9 hold is not above the earlier one (exit 4's "not above today's"). The maxima are
   single events, so one run per side does not compare them.

### Item 4 after GCP run `p20-commit-1` (2026-11-15, agent)

1. **Commits of 100 ms or more (exit 2).** Reproduced locally (`commit-disk --seconds 60`):
   W = 16, 32 commits of up to 818 ms, each dominated by `prepare` — the LSM write stall:
   `commit-disk` ran **without a background executor**, so no storage task flushed the frozen
   16 MiB memtables, the table stalled (`max_frozen`), and committers helped with the flush
   themselves (the p20-commit-1 pattern: every writer once, the section and the WAL syncs
   short). **Fix:** `commit-disk` runs with a `ThreadExecutor` (storage tasks flush and compact
   in the background, as a server does); local rerun: no stall. Instrumentation kept:
   `Engine::take_slow_commits` (with lock statistics on) records the slowest commit split into
   prepare / section wait / sequence / visible wait (publish steps and own leader syncs inside
   it) and counts commits ≥ 100 ms by dominating part; `commit-disk` reports it per run with
   the run's LSM stalls, flushes and compactions.
2. **Rollover zero-fill off the commit path.** With preallocation, a rollover created and
   zero-filled the next segment in the sequence step (16 MiB under the section). Now a
   **spare** segment is prepared outside every lock (`wal::SpareMaker`: a preallocated file
   `wal-spare-<n>.spare`, synced with the directory) by a background task
   (`StorageTask::WalSpare`, with an executor) or `maintain_storage`; the rollover renames it
   to the segment's name and writes its header (header sync, directory sync; the commit
   section's I/O rule admits the rename). Without a spare the rollover creates the segment
   inline as before. Crash semantics: a spare is not a segment name, so the reader never lists
   it; a new writer (create, recovery) removes leftovers; a crash after the rename leaves a
   last segment with a torn or valid header followed by zeros (a torn empty segment, or an
   empty one). The `.spare` suffix matters: checkpoint cleanup deletes `.tmp` files (found by
   the local run). Tests: `spare_segments_become_the_next_segment` (crash at every operation
   of a rollover onto a spare), `spare_segments_survive_checkpoints`,
   `preallocated_segments_on_real_files`.
3. **Gate for preallocated runs.** `suite_commit` runs fio a second time per disk with
   `--fallocate=none --overwrite=1` (the file written in full first, then overwritten, like a
   preallocated segment); `commit-disk --preallocate` gets that run's p50 as `--fio-p50-us`.
   The gate rule is unchanged.
4. **Preallocation is the default** (exit 6's adopt rule met on NVMe in p20-commit-1: W = 1
   `sync_data` p50 217 → 67.6 µs, −69 %): `EngineConfig::wal_preallocation` is
   `WalPreallocation::Auto` (preallocate when the file system prefers it — `StdVfs`, not
   `SimVfs`, whose files live in memory — **and** a background executor prepares spares),
   `On` or `Off`. `commit-disk` sets `On` with `--preallocate`, else `Off`, so the suite keeps
   measuring both. `process_kill` (real files, an executor for LSM) now runs preallocated.
   **Disk cost of `Auto`:** a `StdVfs` database with an executor holds its current segment
   and one spare at full size from the start: 2 × `segment_size` of zeros, 128 MiB with the
   default 64 MiB segments (2 × 16 MiB when LSM tables cap the segment at the default 256 MiB
   memory budget), plus every not yet deleted older segment at full size.
   **Code review of 8b33d43:** a failing spare creation removes its file at once (tolerantly)
   and backs off (it skips 2^k − 1 calls after the k-th consecutive failure, and makes no spare
   after `MAX_SPARE_FAILURES` = 8; rollovers then create segments inline); a failed rename of a
   spare drops it and the rollover falls back to the inline creation instead of failing the
   WAL; leftover spares are removed tolerantly at writer creation; the LSM preallocated crash
   loops run 16 seeds with the per-storage checks restored; the startup script's empty
   `extra` array expands safely under `set -u`.
5. **Local check** (`commit-disk --seconds 60 --paced-seconds 10`, developer VM, not
   authoritative): with the executor and spares, no commit ≥ 100 ms in any run of either
   variant (maxima 57 ms without, 40 ms with preallocation), no LSM stall, 30 rollovers onto
   spares. One earlier local run without preallocation (the executor already on) had 10–32
   commits of 100–300 ms at W = 1–4, dominated by the wait for visibility with the leader's
   own `sync_data` at 315 ms: a WAL `fdatasync` stalled behind the background flushes' and
   checkpoint's writes on the shared ext4 journal. It did not recur; preallocation (no size
   change, no journal commit per sync) is expected to remove it; the GCP runs will show it.

### Callers of the commit section (checked against Phase 19's module map)

Draining (`commit_section`, directly or through `committer_section`, `install_section` and
`maintenance_section`):

| Module | Function | Acquisition |
| --- | --- | --- |
| `ddl` | `create_table`, `create_projection`, `alter_table`, `create_index` | `committer_section` |
| `checkpoint_capture` | `capture_checkpoint`, `capture_header` | `commit_section` |
| `checkpoint_capture` | `checkpoint_flushing` (LSM freezes) | `maintenance_section` |
| `handover` | `handover_step`, `fail_attempt`, `restart_after_overflow`, `restart`, `request_sync_rebuild` | `commit_section` |
| `handover` | `handover_attempt` (attach) | `maintenance_section` |
| `projection` | `merge_projection_runs`, `swap_projection` (follower registration, swap install) | `maintenance_section` |
| `index` | `prune_index` (prune install) | `maintenance_section` |
| `accessors` | `subscribe_at_current` | `maintenance_section` |
| `lsm_control` | `lsm_freeze` | `maintenance_section` |
| `storage` | `storage_step_inner` (memtable run-merge install), `freeze_step` | `maintenance_section` |
| tests | `index::tests::with_writer`, `synchronous::tests::attach_with`, `lib_tests`, `index_file_tests` | `commit_section` |

Not draining (`sequence_section`): `txn::Txn::commit_traced` (sequence step, through
`txn_section`, which keeps the priority gate), `EngineInner::await_visible` (publish step),
`stats::wal_sync_stats`, `stats::conflict_table_len`, `accessors::subscription_count`.

### `commit_ts == visible_ts + 1` assumptions (review finding 9)

`Txn::validate_and_assign` asserts `commit_ts == assigned_ts + 1 == meta.visible_ts + 1`; DDL
assigns `meta.visible_ts + 1` in a drained section (where it equals `visible_ts + 1`);
`publish_one` asserts publication in order; the checkpoint captures read the meta in drained
sections; the stress test's density check uses `assigned`.

## Review log

| Item | Source | Finding | Resolution |
| --- | --- | --- | --- |
| spec | agent review | 1 Drain missed most section holders | Drain in the acquisition function; non-draining variant only for sequence and publish |
| spec | agent review | 2 Publish state without an owner | Flat combining under the one section; all state stays there (ADR-0023 decision 2) |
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
| 1–3 | code review | 1 Bit rot in the final synced group passes as a torn group (no later frame witnesses its sync) | ADR-0023 amendment states the residual window; clean close seals the WAL; the loss is reported at open; tests `bit_rot_in_the_final_synced_group_is_reported_and_seal_closes_the_window`, `bit_rot_in_the_final_synced_group_is_reported_at_open`; no strict mode (note 13) |
| 1–3 | code review | 2 Concurrent `fdatasync` of one file description can succeed after another consumed the error | Syncs serialized under `WalShared::sync_lock` with the failure flag set first; test `syncs_are_serialized_and_a_failure_is_final` |
| 1–3 | code review | 3 An `Async` commit ahead of a `Sync` one waited for its sync | Durability step only if the oldest pending `Sync` is at or before the commit; test `an_async_commit_ahead_of_a_sync_one_does_not_wait_for_its_sync` |
| 1–3 | code review | 4 `CommitOutcomeUnknown` for an append refused before anything was written | `Poisoned` (WAL and sequence step) |
| 1–3 | code review | Optional: leader loops for W = 2 | Not done (note 13 g) |
| 4 | gateway run `p20-commit-1` | Commits ≥ 100 ms at W = 16 (exit 2 missed) | Attribution placed them in `prepare` (LSM stall, no executor in `commit-disk`); executor added (`8b33d43`) |
| 4 | code review | 1 (med-high) A failed spare `make` leaked the file and retried every 1 ms | File removed on failure; exponential skip, stop after 8 failures (`fe31f7e`) |
| 4 | code review | 2 The loosened crash-loop check dropped LSM-with-preallocation coverage | 16 seeds, per-storage asserts restored with a probability bound (`fe31f7e`) |
| 4 | code review | 3–5 Rename failure poisoned the WAL; leftover-spare removal could fail open; bash < 4.4 empty array | Inline fallback; tolerant removal; portable expansion (`fe31f7e`) |
| 4 | code review | 6 Disk cost of `Auto` unstated | Implementation notes |

## Retro

- **Exits:** 2 met (W16/W1 6.62× NVMe and 7.78× pd without preallocation, 4.74× and 7.53× with
  it; B p99 0.38 / 0.16 ms; max commit 47 ms), 5 reported (0.2 % spread), 6 met (NVMe
  `sync_data` p50 −66 %; preallocation adopted as the default for real files).
- **The first gateway run paid for itself.** `p20-commit-1` failed exit 2 on 100 ms commits
  that no local `SimVfs` test could show; the slow-commit attribution pinned them on a bench
  without a background executor within one local repro. The attribution stays in `commit-disk`.
- **Preallocation needed its own fio baseline.** fio's default job is not comparable with an
  in-place overwrite; the gate now uses an overwrite job per disk.
- **Probabilistic coverage asserts flake.** Two crash-loop asserts ("some Async commits lost",
  "a torn group was recovered") failed intermittently; both were made deterministic or bounded.
  New coverage asserts should come with a probability bound or a forced case.
- **Two writers do not group** under the handoff rule; recorded, not changed (results).
- The e-shop did not move (CPU-bound on facets), as Phase 18 predicted.

