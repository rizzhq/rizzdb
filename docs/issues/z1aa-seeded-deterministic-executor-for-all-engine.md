---
id: ISS-z1aa
title: "Seeded deterministic executor for all engine concurrency in simulation"
status: planned
priority: P1
milestone: MS-0037
depends: []
created: 2026-12-14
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
