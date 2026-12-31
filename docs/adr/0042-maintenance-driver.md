# ADR-0042 — The engine drives its own maintenance

- **Status:** accepted
- **Created:** 2026-11-28
- **Amends:** [ADR-0011](0011-deterministic-io-and-simulation.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0039](0039-owned-sessions-and-engine-close.md)
- **Amended by:** [ADR-0092](0092-online-consistency-checker-and-background.md), [ADR-0120](0120-server-cgroup-aware-resource-auto-sizing-and.md)
- **Related:** [ADR-0019](0019-lock-hold-invariant.md)

## Context

An engine opened with `EngineConfig::default()` has no executor: nothing flushes, compacts,
checkpoints or preallocates WAL segments unless the embedder calls `maintain()`, and nothing
in the engine calls `gc()` at all. With an executor, `ThreadExecutor` gives every task its own
OS thread that polls every millisecond, never prunes a finished task, and the storage task
maps every error to "idle". Dropping the engine discards the WAL seal error and abandons a
compaction in progress. Multiple architecture reviews identified this as the reason the engine
cannot be operated. [ADR-0011](0011-deterministic-io-and-simulation.md) decided that background work runs on a seeded deterministic
executor; no such executor exists (its 2026-11-26 audit amendment).

## Decision

1. **Maintenance is on by default.** `EngineConfig::maintenance` is
   `Maintenance::Background { workers }` by default (`workers` = 2). `Maintenance::Manual` keeps
   today's behaviour (the caller runs `maintain()`); `Maintenance::Executor(Arc<dyn Executor>)`
   lets tests and a future server supply the executor. WAL preallocation `Auto` resolves as
   today (on when maintenance is not manual and the VFS prefers it).
2. **One worker pool woken by work.** `WorkerPool` replaces `ThreadExecutor`: a fixed number
   of threads take ready tasks from one queue. A task's step returns `Progress` (ready again),
   `Idle` (parked until woken or until the fallback tick) or `Done` (removed from the pool).
   Whoever creates work wakes the task that does it (`TaskHandle::wake`): a commit that
   freezes a memtable or crosses a WAL threshold, a flush that installs a file, a failed step
   whose retry time is set (the pool's timer wakes it), a DDL statement. **The fallback tick
   (`maintenance_tick`, 100 ms) wakes every parked task**, so a missing wake costs latency,
   not liveness. A finished or stopped task leaves the pool's tables.
3. **Garbage collection is a task.** A `Gc` task calls `Engine::gc` when it is due: at least
   `gc_interval` (1 s) since the last pass and at least one commit, pin release or DDL since.
   `gc()` stays public and keeps its protocol; the task is only its caller.
4. **A background failure is kept, logged and returned.** Each task's failing step records
   `BackgroundError { task, error, failures, since }` in the engine; a later success clears
   it. `Engine::background_errors()` returns the current ones. A write that gives up waiting
   on backpressure returns the failing task's error as its cause (`WriteStalled`'s new
   `cause` field); `Engine::close` returns the
   first unresolved one. A task that panics is recorded the same way and, as today, the
   engine's dead-task paths take over its work or poison the engine.
5. **Events instead of a logging dependency.** The engine reports through
   `EngineConfig::events: Arc<dyn EventSink>` a typed `Event` (task failed, task recovered,
   checkpoint, flush, compaction, GC pass, close). The default sink writes failures and
   recoveries to stderr, one line each; an embedder maps events to its logger. No `log` or
   `tracing` dependency in the engine crates.
6. **Close is explicit and fallible.** `Engine::close(self) -> Result<()>` stops new work,
   lets the compaction job in progress finish its remaining steps (one job, not the backlog),
   stops the tasks, seals the WAL and returns the first error of the seal or of an unresolved
   background failure. `Drop` runs the same steps and reports an error as an event.
   `Engine::settle(timeout) -> Result<bool>` runs until no task has work (the bench's
   `settle_storage`, moved into the engine); for that a storage step tells `Busy` (another
   thread holds the tree) from `Idle`.
7. **[ADR-0011](0011-deterministic-io-and-simulation.md)'s seeded executor is narrowed, not built in full.** Under the `testing` feature
   a `SeededExecutor` runs ready background tasks on the calling thread in an order drawn
   from `RIZZDB_SEED`; simulation tests that want interleaved maintenance use it. Transaction
   drivers stay on OS threads and loom, as built. [ADR-0011](0011-deterministic-io-and-simulation.md) is amended accordingly.

## Alternatives considered

- **Keep the default without an executor and document `maintain()`:** leaves background maintenance unscheduled by default.
- **Pure event-driven wake-ups with no tick:** a lost wake-up is a liveness defect that only
  shows under load; the tick bounds it at 100 ms for ten wake-ups per second per engine.
- **An async runtime:** a dependency and a colouring of the engine's API for five tasks.
- **Fail commits while a background task fails:** turns a transient compaction error into an
  outage; backpressure already bounds the damage and now names its cause.
- **The `log` crate:** small, but events are typed, testable and free of a global logger.
- **[ADR-0011](0011-deterministic-io-and-simulation.md) in full (transaction drivers on a seeded executor):** a rewrite of the test
  suite's concurrency for a property loom and the model already cover at the points that
  matter; reconsidered alongside multi-connection server scheduling.

## Consequences

- Tests that rely on nothing running in the background state `Maintenance::Manual`; about
  200 construction sites change mechanically.
- An engine now owns threads by default; an embedder with several engines shares a pool
  through `Maintenance::Executor`.
- GC runs concurrently with everything by default, which the reviews' benchmarks never did;
  the close measurement shows its cost.
- Revisit the worker count and the GC policy alongside server admission control and priorities.

## Amendments

### 2026-12-19 — [ADR-0092](0092-online-consistency-checker-and-background.md)

Adds opt-in rate-limited background storage scrubbing (`TaskName::Scrub` / `Engine::scrub_step`) on `WorkerPool`.

### 2026-12-28 — [ADR-0120](0120-server-cgroup-aware-resource-auto-sizing-and.md)

Auto-sizes `rizzdb-server` CLI background maintenance workers to `floor(effective_cpus).clamp(1, 4)` from cgroup/host CPU limits.
