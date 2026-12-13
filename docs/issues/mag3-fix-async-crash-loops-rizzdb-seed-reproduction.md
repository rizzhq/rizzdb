---
id: ISS-mag3
title: "Fix async_crash_loops RIZZDB_SEED reproduction skipping untargeted crash_loop_durability branch"
status: planned
priority: P1
milestone: MS-0030
depends: []
created: 2026-12-13
---

# ISS-mag3 — Fix async_crash_loops RIZZDB_SEED reproduction skipping untargeted crash_loop_durability branch

## Goal

In `crates/rizzdb-bench/tests/slow/crash_loop.rs`, `async_crash_loops()` runs one targeted seed via
`crash_loop_targeted` and then `seeds - 1` untargeted seeds via `crash_loop_durability(..., s ^ 0x51a7_ed01)`
guarded by `if seed::env_seed().is_none() && seeds > 1`. When a failure occurs inside the untargeted
`crash_loop_durability` loop, `rizzdb_seed` prints a `RIZZDB_SEED=<seed> cargo nextest run ...`
reproduce command — but setting `RIZZDB_SEED=<seed>` skips the untargeted loop entirely and runs
only `crash_loop_targeted`, so the printed command silently passes instead of reproducing the
failure.

Fix `async_crash_loops` (and audit any other `env_seed().is_none()` guards across `rizzdb-bench` /
workspace tests) so that running the printed `RIZZDB_SEED=<seed>` reproduce command reliably
reproduces failures from both the targeted and untargeted branches.
