---
id: ISS-mag3
title: "Fix async_crash_loops RIZZDB_SEED reproduction skipping untargeted crash_loop_durability branch"
status: done
priority: P1
milestone: MS-0030
depends: []
created: 2026-12-13
closed: 2026-12-13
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

## Behavior

1. **Fix `async_crash_loops` (`crates/rizzdb-bench/tests/slow/crash_loop.rs`):**
   - Remove the `seed::env_seed().is_none()` guard that skipped the untargeted
     `crash_loop_durability(..., s ^ 0x51a7_ed01, ...)` branch whenever `RIZZDB_SEED` was set.
   - Route the targeted and untargeted branches through a testable `run_async_crash_branches`
     helper that runs `seed::history_seeds(1)` on the targeted branch and (whenever `seeds > 1`)
     `seed::history_seeds(seeds - 1)` on the untargeted branch. With `RIZZDB_SEED=<seed>`,
     `history_seeds` returns `[seed]` for both branches, deterministically reproducing failures
     from either branch.
2. **Audit & normalize workspace `RIZZDB_SEED` / `env_seed()` sites:**
   - Verified all other 26 `env_seed().is_none()` / `env_seed().is_some()` sites across
     `rizzdb-txn`, `rizzdb-query`, `rizzdb-log`, and `rizzdb-model`: every remaining guard only
     skips aggregate multi-seed coverage thresholds or deduplicates fixed-seed sets whose body is
     identical to the reproduced branch.
   - Normalize raw `std::env::var("RIZZDB_SEED")` parsers in `crash_loop.rs`,
     `rizzdb-txn/tests/fast/{keys,persisted_recovery}.rs`, and
     `rizzdb-query/tests/{fast/sqllogictest,diff/slt_corpus}.rs` to use `rizzdb_seed::env_seed()`
     (and accept both `0x` and `0X` hex prefixes in `rizzdb_seed::env_seed()`).

## Tests

- Unit tests in `tests/seed/src/lib.rs` covering `parse_seed` (decimal, `0x`, `0X`),
  `history_seeds_for` (`env_seed` precedence over `cap` and `count`), and two-branch reproduction.
- Regression test in `crates/rizzdb-bench/tests/slow/crash_loop.rs` proving `RIZZDB_SEED=`
  executes and reproduces failures in both targeted and untargeted `async_crash_loops` branches.
- End-to-end verification running `RIZZDB_SEED=42 cargo nextest run -p rizzdb-bench --test slow async_crash_loops_recover_a_prefix_on_lsm_storage`
  and `scripts/check-closeout.py --changed`.

## Outcome

Delivered as specified:

- Refactored `async_crash_loops` in `crates/rizzdb-bench/tests/slow/crash_loop.rs` around
  `run_async_crash_branches` so setting `RIZZDB_SEED=<seed>` runs both the targeted branch
  (`crash_loop_targeted(..., s, ...)`) and the untargeted durability branch
  (`crash_loop_durability(..., s ^ 0x51a7_ed01, ...)`) once each instead of skipping the untargeted
  branch.
- Audited all 26 remaining `env_seed().is_none()` / `env_seed().is_some()` sites across `rizzdb-txn`,
  `rizzdb-query`, `rizzdb-log`, and `rizzdb-model` (confirmed every one guards only aggregate
  multi-seed coverage minimums or deduplicates fixed-seed sets with identical test bodies), and
  normalized raw `std::env::var("RIZZDB_SEED")` parsers in `crash_loop.rs`, `keys.rs`,
  `persisted_recovery.rs`, `sqllogictest.rs`, and `slt_corpus.rs` to `rizzdb_seed::env_seed()`.
- Extended `rizzdb_seed` (`tests/seed/src/lib.rs`) to accept both `0x` and `0X` hex prefixes,
  added `history_seeds_for`, and added regression unit tests in `tests/seed/src/lib.rs` and
  `crates/rizzdb-bench/tests/slow/crash_loop.rs`.
- **Verification (local checks):** `rizzdb-seed` unit tests `5/5` passed;
  `RIZZDB_SEED=42 cargo nextest run -p rizzdb-bench --test slow` confirmed `iterations: 4` (2
  targeted + 2 untargeted) and passed `async_crash_loops_env_seed_reproduces_both_targeted_and_untargeted_branches`;
  `scripts/check-closeout.py --pre-push` green. Hosted push CI pending via `watch-ci.py`.
