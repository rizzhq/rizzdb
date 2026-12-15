---
id: ISS-z1aa
title: "Seeded deterministic executor for all engine concurrency in simulation"
status: done
priority: P1
milestone: MS-0037
depends: []
created: 2026-12-14
adrs: [ADR-0011]
closed: 2026-12-15
---

# ISS-z1aa — Seeded deterministic executor for all engine concurrency in simulation

## Goal

ADR-0011 decided that all simulation concurrency (background compaction, index builds,
checkpoints, commit-stream consumers, and the test's transaction drivers) runs on one seeded
deterministic executor. Its 2026-11-26 audit amendment records that this executor was never built:
deterministic tests call `Engine::maintain` or step hand-written manual executors, and
`ThreadExecutor` (`crates/rizzdb-txn/src/executor.rs`) is the only `Executor` in engine code. So
interleavings of foreground transactions with background work are explored only by small
`shuttle` scenarios, never by long seeded histories.

When this closes: a `SimExecutor` implementing `Executor` schedules every background task and
test driver from a single seed (with `SimClock` time advancing only through it), engine blocking
points (locks, queue waits) yield to it instead of parking OS threads, a failing schedule
reproduces exactly from `RIZZDB_SEED=`, and ADR-0011 is amended to describe the executor as built
(blocking contract, what still uses OS threads and why). Study first:
`refs/tigerbeetle/docs/internals/vopr.md`, `refs/tigerbeetle/src/testing/`.

## Outcome

Delivered as specified, under `--cfg shuttle` (feature `testing`) in `rizzdb-txn`:

- **`SimExecutor`** (`executor/sim.rs`) implements `Executor`: each background task and each
  test driver (`spawn_driver`, plus the test body) is a shuttle fiber, and one seed
  (`SimConfig::new(seed)`, `RIZZDB_SEED`) picks the next fiber at every synchronization point.
  A failing run prints its exact reproduce command (`RIZZDB_SEED=… RUSTFLAGS="--cfg shuttle"
  CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib <test>`).
- **Time** is the executor's `SimClock`, moved only by a clock fiber that `QuiescentScheduler`
  runs when no other fiber can run, to the earliest pending timer (`wake_at`, the fallback
  tick, `SimExecutor::sleep`, a bounded wait announced by `Clock::before_wait`). A wait no timer
  ends is reported as a deadlock, and time past `time_limit` as a liveness failure.
- **Blocking points yield:** the maintenance mutexes of representations, ordered-index build
  jobs, `RepControl`'s coverage wait and the result hand-off of `run_parallel` and of parallel
  group encoding (a one-shot slot replacing `std::sync::mpsc`) use the `rizzdb_sync::sync`
  engine primitives (std in production builds).
- **Seeded histories:** `shuttle_sim_bank_history_reproduces_and_holds_its_oracles` runs 8
  seeds of 4 drivers × 200 operations (transfers, account churn, audits, foreground
  checkpoints and GC, disk images, an ordered and a bitmap index built online) over tiny LSM
  limits with every background task on the executor: about 500 commits, 5–30 write
  conflicts, 25–45 crash images and 500–1,000 task steps per seed, with storage, checkpoint,
  build, GC and bitmap-index progress. Oracles: snapshot totals, reads and final state equal
  the commit-order replay, each image recovers to a prefix holding every commit acknowledged
  before it, and two runs of a seed have the same fingerprint (8 seeds × 2 runs in about 5 s,
  release). Write conflicts and `SchemaChanged` refusals during the online index
  builds (ADR-0029) count as refused writes. Executor tests cover determinism, deadlock
  reporting (a wait no timer ends, and drivers waiting with no deadline while tasks only tick
  idle for 1,000 rounds), that shutdown keeps the clock running until every task has left, and
  that a failing schedule (a lost update) fails again from its seed.
- ADR-0011 amended (blocking contract, what still uses OS threads and why).

Gate: local checks only — `scripts/check-closeout.py --pre-push` and the `shuttle_` suite
(`RUSTFLAGS="--cfg shuttle" cargo test -p rizzdb-txn --release --lib shuttle_`, 13 tests);
the nightly `shuttle` job runs the new tests through its existing `shuttle_` filter.

Independent review (concurrency): no P0/P1. Applied: the clock fiber ran out at shutdown
before tasks left (a task in a clock-bounded wait could hang shutdown), and a deadlock with
idle tasks only surfaced as the time limit; the history test reports through the executor's
reproduce command instead of `for_seeds`' (which omits `--cfg shuttle`) and skips its coverage
asserts for a single `RIZZDB_SEED`.
