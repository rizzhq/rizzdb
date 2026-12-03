# Phase 30b — Self-driving engine, benchmark harness and close measurement

- **Status:** Approved (decision-log row 113)
- **Log:** `docs/archive/phases/logs/phase-30b-log.md`
- **Plan section:** `docs/p3-plan.md#phase-30b--self-driving-engine-benchmark-harness-and-close-measurement`
- **ADRs:** 0042 (new), 0011 (amended)

## Goal and exit criteria

P3's criterion 4 (the engine runs itself) and criterion 6 (re-measured once, with maintenance
on), and the 14 triage rows placed in 30b.

1. **Default configuration runs unattended.** A test opens an engine with
   `EngineConfig::default()`, only commits and reads, and observes from engine statistics a
   flush, a compaction, a checkpoint, a WAL spare made (on a VFS that prefers it) and a GC pass
   that pruned a version; the WAL's retained bytes and the version count stay under bounds
   the test states.
2. **A background failure reaches the caller as a typed error.** With an injected fault in
   each of flush, compaction, checkpoint, spare making and GC: `background_errors()` names the
   task and the error; a write stalled by that failure returns it as its cause; `close()`
   returns it; a later success clears it. No step maps an error to idle without recording it.
3. **No polling.** An idle engine's workers make no more than the fallback tick's wake-ups
   (a test counts task steps over a simulated second); the pool holds no finished task.
4. **Close.** `Engine::close` returns the seal error (fault test); after `close` no compaction
   output is orphaned (a reopen's orphan scan removes nothing); `Drop` without `close`
   reports through the event sink.
5. **Harness.** The e-shop runs with the default configuration (maintenance, preallocation
   and GC on), reports per-window counts of flushes, compactions, checkpoints and GC passes,
   and marks a run "not steady" when a window holds no checkpoint or no compaction. The
   analytics cross-check compares every result row of every query automatically and fails
   the run on a difference. Runs take different seeds.
6. **Scripts.** The gateway's and the startup script's listed defects are fixed (below).
7. **Close measurement.** One launch on the P2 host type by the protocol below, fixed here
   before any data; results beside P2's in `docs/archive/experiments/phase-30b-results.md`. The
   figures are reported; a regression against P2 is reported to the user, not tuned away
   (P3 does no performance work).

## Scope

In: ADR 0042; `rizzdb-txn`'s executor, task set, close and settle; `rizzdb-bench`'s e-shop
commands; `scripts/bench/`.

Out: metrics beyond the counts the harness needs (P4 / 37); priorities and admission between
maintenance and queries (P4); the unexplained 238–285 ms one-row commit after a bulk load
(suggestions; the measurement will show whether it matters); any tuning after the measurement.

**Order against Phase 29c.** 29c regroups `Engine`'s fields (`tasks: Tasks`) and moves the
index code. Items 1–8 below edit the same files, so they start after 29c closes. Items 9–13
(harness correctness and scripts) touch only `rizzdb-bench` and `scripts/bench/` and may start
now.

## Design

### Types and interfaces (ADR 0042)

```rust
pub enum Maintenance { Background { workers: usize }, Manual, Executor(Arc<dyn Executor>) }

pub enum Step { Progress, Idle, Done }           // unchanged
pub trait Executor: Send + Sync {
    fn spawn(&self, name: TaskName, task: Box<dyn FnMut() -> Step + Send>) -> TaskHandle;
    fn shutdown(&self);
}
impl TaskHandle { pub fn wake(&self); pub fn wake_at(&self, t: MonoTime); pub fn stop(&mut self); }

pub struct BackgroundError { pub task: TaskName, pub error: Error, pub failures: u32, pub since: MonoTime }
impl Engine {
    pub fn background_errors(&self) -> Vec<BackgroundError>;
    pub fn close(self) -> Result<()>;
    pub fn settle(&self, timeout: Duration) -> Result<bool>;   // true: no task has work
}

pub trait EventSink: Send + Sync { fn event(&self, e: &Event); }
#[non_exhaustive] pub enum Event { TaskFailed { .. }, TaskRecovered { .. }, Flushed { .. },
    Compacted { .. }, Checkpointed { .. }, GcPass { .. }, Closed { .. } }
```

`EngineConfig` gains `maintenance` (replacing `executor`), `maintenance_tick` (100 ms),
`gc_interval` (1 s) and `events`.

Contract changes (public behaviour; anything else found is reported, not changed):

- `EngineConfig::executor` is replaced by `maintenance`; the default runs maintenance.
- `Error::WriteStalled` gains `cause: Option<Box<Error>>` (the failing task's error; `None`
  when the stall is plain load). No new variant.
- With `Background` (as with an executor today) a stalled committer waits for the task
  instead of helping; helping remains under `Manual`.
- `Engine::close` is new; `Drop` keeps working and now reports instead of discarding.
- `Executor::spawn` takes a task name; `ThreadExecutor` is removed (`WorkerPool::new(n)`
  replaces it for callers that built one).

Invariants:

- **I1** A task parked as `Idle` runs again within `maintenance_tick` of a wake or of the
  tick, whichever is first; `wake` on a running task makes it run once more after the step.
- **I2** At most one step of a given task runs at a time (as today, one thread per task).
- **I3** A step's error is recorded before the step returns; only a successful step of the
  same task clears it.
- **I4** After `close` returns `Ok`, the WAL is sealed, no task runs and no compaction job
  is in memory.
- **I5** The engine's behaviour under `Maintenance::Manual` is today's without an executor.

### Algorithms

**Pool.** One mutex-protected state: a ready queue, a parked set, a timer heap of
`(Instant, task)`, and a condition variable. A worker takes the queue's head, runs one step
outside the lock, then re-queues (`Progress`, at the tail: round robin, so one busy task
cannot starve the others beyond `workers − 1` steps), parks (`Idle`) or drops the task
(`Done`). A worker with an empty queue waits until the earliest of the timer heap's head and
the next tick. A wake during a step sets a flag that turns `Idle` into re-queue. Time comes
from the engine's `Clock` (`MonoTime`); the pool registers with `Clock::on_advance`, so a
move of a test clock wakes the workers and timer tests are deterministic.

**Wake points.** Commit: after publishing, if it froze a memtable, crossed
`checkpoint_wal_bytes` or took the last WAL spare, it wakes the storage, checkpoint or spare
task (an atomic load when nothing is due). A flush that installs wakes the same table's
storage task (compaction) and the checkpoint task. A failing step calls
`wake_at(retry_at)`. A released pin and a commit mark GC as having work. DDL wakes what it
spawns. Index tasks keep their wake through `progress`.

**GC task.** Due when `gc_interval` has passed since the last pass ended and the engine's
commit count, pin-release count or schema version changed since. One pass per step;
`GcStats` goes to the event sink. An error cannot occur today (`gc` returns no `Result`); a
panic is recorded as for any task.

**Errors.** `storage_step`, `wal_spare_step`, `checkpoint_step` and `build_step` record
their error in `Engine`'s `background: Mutex<BTreeMap<TaskName, BackgroundError>>` at the
places that today return `Idle`; the per-tree compaction errors after the first are counted,
not dropped. Backpressure's give-up path looks the map up for the table's storage task and
the checkpoint task.

**Close.** (1) Close the gate as today. (2) For each tree with a compaction job in memory,
run `compact_step` until `Finished` or an error (bounded by the job's remaining inputs).
(3) Stop tasks and shut an owned pool down. (4) Seal the WAL. Returns the first error of
(2), (4), then of the background map. `Drop` calls the same function when `close` was not
called and sends `Event::Closed { error }`.

**Settle.** Loop: run every task's step on the caller until all return `Idle` and no step
reported `Busy`; `CompactStep::Busy` and its storage-step counterpart are returned where a
`try_lock` on the tree fails today. With `Background`, settle waits for the pool to drain
the same way through a "work generation" counter instead of stepping itself.

**`wait_until_covered`** waits on a condition variable with the deadline; no `yield_now`.
Every change of an index's coverage notifies it (the handover's existing notification where
it covers the change, a new notify where it does not; the item lists the sites in the log).

**Seeded executor (`testing`).** Holds spawned tasks; `run_until_idle(&self)` steps a ready
task picked by an RNG seeded from `RIZZDB_SEED` until all are idle. One existing maintenance
test file moves from its hand-written `Manual` executor to it; the others may follow in P4.

### Concurrency

The pool's lock is a leaf: no engine lock is held while taking it (`wake` is called after
the commit section and after tree locks are released) and no step runs under it. `close`
holds no engine lock while joining workers. Loom: a model of park/wake/tick with two workers
and one task shows no lost wake without the tick (the tick is the second line of defence,
not the argument) and I2.

### Harness and protocol

- **E-shop run:** default configuration plus the bench's LSM settings; no `gc()`,
  `checkpoint()` or `maintain*` call during the measured run; `engine.settle` and `close` at
  the end, their time reported apart.
- **Steady state:** the report holds, per measuring window, flushes, compactions,
  checkpoints, GC passes, WAL bytes retained and version count at start and end. A window
  without a checkpoint or without a compaction is marked "not steady" and does not count for
  a criterion.
- **Cross-check:** `eshop-analytics` writes each query's full result as CSV; the DuckDB side
  writes the same; `scripts/bench/compare-results.py` compares row by row (exact for
  integers and strings, relative 1e-9 for floats, row order by the query's `ORDER BY`, else
  sorted) and exits non-zero on a difference. Each cold query runs after dropping the page
  cache and reopening the engine.
- **Gateway:** one HTTP session per thread; a timeout on every request; the token passed by
  a credential helper or header, not in `git clone` arguments; the image pinned by digest.
- **Startup script:** `set -euo pipefail` semantics for the DuckDB side, `fio` and the
  upload (a failure fails the run and is in the manifest); the DuckDB download verified by
  SHA-256.

**Close measurement protocol (fixed before data).** One launch, P2's machine type and disk
(`docs/bench-gcp.md`), commit = the phase's last code commit, budget ≤ $5.

1. Three e-shop runs, **seeds 1, 2, 3**, each P2's commands for criteria 1–3 and 6 with the
   maintenance-on harness, each long enough for at least three checkpoints (duration set
   once from a local run before launch and recorded in the log before launch).
2. Reported per run and as the median of three: commits/s closed loop; checkout p50, p99
   and **p99.9** at 50 % load; the largest `commit()`; filtered facet p99; criterion 6's
   ratio to WAL-only at 100 commits/s over a run in which a checkpoint fired.
3. Analytics at 10 M lines: **Q1**, Q2, Q3, warm and cold, against DuckDB with 1 thread (as
   P2), DuckDB at its default thread count, and the current DuckDB release beside P2's
   pinned one; the automatic cross-check must pass.
4. P2's targets are printed beside each figure with "met / not met"; a "not steady" run is
   reported as such and not replaced. Nothing is re-run after the data is seen; a launch
   that produces no data for an infrastructure reason is reported and a second launch is
   the user's decision.

## Test plan

| Test | Proves |
| --- | --- |
| Default-config unattended run (reference, LSM and column storage; tiny LSM settings) | 1 |
| Fault per task: recorded, returned by a stalled write and by `close`, cleared on success | 2 |
| Step count of an idle engine over a simulated second; pool tables empty after tasks end | 3 |
| Pool unit tests on the manual clock: tick, `wake_at`, wake during a step, round robin; loom model | I1, I2 |
| Seal fault in `close`; close during a multi-step compaction, reopen finds no orphan | 4, I4 |
| The whole suite under `Maintenance::Manual` where it was written without an executor | I5 |
| Differentials unchanged; the crash campaign unchanged under `Manual` (deterministic) plus 50 seeds with `Background` | 6 of P3 |
| `compare-results.py` self-test (equal, float within and beyond tolerance, missing row) | 5 |
| Harness test: a short e-shop run reports the counts; a window without a checkpoint is "not steady" | 5 |
| Script lint; a dry run of the startup script's failure paths with stubbed tools | 6 |

Every new timing-dependent test uses the manual clock or passes the 200-run load rule.

## Open questions

None.

## Work items

Status: `Pending` → `Implemented` → `Reviewed`. Trailer `Work-Item: phase-30b/<#>`.

| # | Item | Acceptance | Est. prod / test | Depends on | Status | Commits |
| --- | --- | --- | --- | --- | --- | --- |
| 1 | `WorkerPool`, `TaskHandle::wake`/`wake_at`, tick; `ThreadExecutor` removed; `SeededExecutor` | I1, I2; criterion 3; loom model | 260 / 350 | 29c | Implemented | `0278fa4` |
| 2 | `Maintenance` in `EngineConfig`, default `Background`; tests state `Manual` | I5; suite green in the default, tiny and column runs | 60 / 250 (mechanical) | 1 | Implemented | `28b51c0` |
| 3 | Wake points in commit, flush, DDL, retry | criterion 3 with work arriving; no step lost in the unattended test | 60 / 80 | 1 | Implemented | `87145c2` |
| 4 | GC task | criterion 1's GC part; `gc()` still callable concurrently with the task | 50 / 80 | 2 | Implemented | `b12130f` |
| 5 | `BackgroundError`, recording at every swallowed error, stall cause | criterion 2 | 110 / 200 | 2 | Implemented | `f238423` |
| 6 | `EventSink`, `Event`, stderr default | events asserted in items 4, 5, 7 tests | 80 / 40 | 2 | Implemented | `553ef10` |
| 7 | `Engine::close`, `Drop`, compaction job finished; finished build tasks pruned | criterion 4, I4 | 90 / 150 | 5, 6 | Implemented | `954ffb5`, `2066969` |
| 8 | `Busy`, `Engine::settle`, `wait_until_covered` waits | bench `settle_storage` deleted; no `yield_now` loop | 70 / 80 | 7 | Implemented | `2066969` |
| 9 | Full-result cross-check: CSV output, `compare-results.py`, cold queries really cold | criterion 5's cross-check | 60 / 120 (+150 Python) | — | Reviewed | `a49bc3f`, `10a03d2`, `78f05f2` |
| 10 | Seeds varied; per-window report fields with "not steady" (counts read from existing statistics) | criterion 5 | 80 / 60 | — | Reviewed | `f79b554` |
| 11 | Gateway fixes | criterion 6 | 60 Python | — | Reviewed | `75e8473` |
| 12 | Startup-script fixes | criterion 6 | 80 shell | — | Reviewed | `1be0fd4` |
| 13 | E-shop on the default configuration, settle and close reported | criterion 5; `check-bench-plain.sh` | 40 / 30 | 8, 10 | Implemented | `bb12ef1`, `12225b6` |
| 14 | Close measurement and results document | criterion 7 | 0 | 1–13 reviewed, gate | Pending | |

Expected net: about +900 production lines (the driver is new code; `ThreadExecutor`, the
bench settle loop and three `Manual` executors go), +1 400 test lines.

Reviews, each by a fresh agent: items 1–3 at `ultra` (concurrency, liveness); 4–8 at `ultra`
(error paths, close, durability of the seal); 9–10 and 13 at `high`; 11–12 at `high`. The
protocol above is reviewed with items 9–10. Each batch's done gate is the full checks with
`--no-fail-fast` and a crash campaign; the phase gate adds one unattended run of 10 minutes.

## Cut rules

Nothing that criterion 4 of P3 names is cut by the coordinator. In order, by a decision-log
row: `SeededExecutor` (ADR 0011 then stays "differs from the code", amended); events other
than failure and recovery; the current-DuckDB column of the measurement. Liveness or
resource-bound defects found here are fixed here or go to the user.

### Amendment (2026-11-28, decision row 114; before any measurement data)

- **Window report:** GC passes and WAL bytes retained need counts the engine does not
  expose. Item 4 adds the GC pass count, item 13 the WAL bytes retained and both report
  fields; item 10 is the other fields.
- **Protocol step 1:** P2's equal-work run for criterion 6 (`wa-eq-100`, 6 000 s) runs once,
  with seed 1; `wa-lsm-100` runs for each of the three seeds. Three equal-work runs do not
  fit the gateway's four-hour limit. If the whole suite's planned time still exceeds the
  limit or the budget when item 14 sums it, the user decides what is dropped.
- **Protocol step 1, e-shop duration (2026-11-29, row 130):** 240 s per run, the user's
  choice; "at least three checkpoints" does not fit the four-hour limit on the default
  configuration.
- **Protocol step 3:** the current DuckDB release is the newest release on the day item 9's
  fix is committed, pinned by SHA-256 like P2's.
- **Boot image:** the VM's image family is not pinned; the resolved image name is recorded.

### Amendment (2026-11-29, decision row 128; the user's decision; before any measurement data)

- **Cut:** `SeededExecutor` (item 1; ADR 0011 stays "differs from the code"); events other
  than `TaskFailed`, `TaskRecovered` and `Closed` (item 6); the current-DuckDB column of
  protocol step 3 (DuckDB with 1 thread and at its default thread count stay).
- **Reviews and gates (prototype mode):** one independent review over items 1–8 instead of
  two at `ultra`; no review of item 13; one run of the full checks with a crash campaign at
  phase close, including the 10-minute unattended run; no gate per batch.

## Outcome and retro

Closed 2026-11-29. Local checks only (GitHub Actions is refused for billing).

| Criterion | Verdict |
| --- | --- |
| 1 Unattended default configuration | Met: `the_default_configuration_runs_unattended` (scaled-down sizes, real files); a 600 s local e-shop on the unchanged default: steady, 41 flushes, 40 compactions, 2 checkpoints, 588 GC passes, WAL retained ≤ 64 MiB. |
| 2 Background failure as a typed error | Met for flush, compaction, checkpoint, spare; GC cannot fail; a task panic is `Error::TaskPanicked` (new variant, review D2). |
| 3 No polling | Met (`an_idle_engine_steps_only_at_the_tick`, loom `loom_pool_wake_is_never_lost_without_the_tick`). |
| 4 Close | Met with one clarification: after `close` no compaction *output* is orphaned; a reopen's scan still removes the finished compaction's retired inputs, which are deleted at the next checkpoint's cleanup by design. The parenthesis "removes nothing" is therefore not literally true. |
| 5 Harness | Met. |
| 6 Scripts | Met (items 9–12). |
| 7 Close measurement | Done: one launch, `p3-close-1`, 3 h 32 min, about $1; [results](../experiments/phase-30b-results.md). Protocol deviations: e-shop 240 s (row 130), so closed-loop windows hold one checkpoint and half-load windows none ("not steady"); no current-DuckDB column (row 128). |

Review: one independent review over the pool, wake points, background errors, close/settle and
30a item 12's `try_attach`; three defects (one Major: a stale checkpoint error outlived a
successful checkpoint), all fixed with tests (`b400a51`, `d97f8cd`, `73717d5`). Full checks and
the crash campaign (seeds 3900–3949, 300/300) passed on `73717d5`.

Accepted deviations: `SeededExecutor` kept although cut (built before the cut); two wakes beyond
the list (`rebuild_index` wakes the index task, a stalling committer wakes the table's storage
task); with a caller's `Maintenance::Executor` a failed step retries at the tick, not at its
backoff end; the two interleavings of review D1 are fixed by reasoning, without a deterministic
test.

Regressions against P2 (reported, not tuned; no gate missed): half-load checkout p99 4.789 ms
against 4.514 ms; equal-work ratio at 100 commits/s 4.451 against 4.159 (one seed). Commits/s
are 1 568 against 1 341 and half-load p99.9 is 9.6 ms against 86.1 ms.
