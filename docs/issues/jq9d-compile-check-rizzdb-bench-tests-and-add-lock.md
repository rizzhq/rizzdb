---
id: ISS-jq9d
title: "Compile-check rizzdb-bench tests and add lock-clock and crash-seed coverage in push CI"
status: done
priority: P2
depends: []
created: 2026-12-18
closed: 2026-12-18
---

# ISS-jq9d — Compile-check rizzdb-bench tests and add lock-clock and crash-seed coverage in push CI

## Goal

Push CI (`ci.yml`) and `scripts/check-closeout.py --pre-push` skip compiling `rizzdb-bench`
integration tests (`capture_bound`, `slow`), so deleting or changing engine APIs can pass push CI
and fail only in `nightly.yml`. In addition, `RowLockTable::wait_on_node` lacked a unit test
verifying that synchronous `Clock::before_wait` advances cannot self-deadlock on `node.state`, and
push CI had no fast multi-writer crash-loop smoke.

When this issue closes:
- `scripts/check-closeout.py --pre-push` and `.github/workflows/ci.yml` compile-check `rizzdb-bench`
  tests (`cargo test -p rizzdb-bench --no-run`).
- `crates/rizzdb-txn` has a deterministic unit test verifying `RowLockTable::wait_on_node` releases
  its lock across synchronous `Clock::before_wait` advances without deadlocking.
- A fast 1-seed multi-writer crash smoke runs in `profile.ci` (under ~2s).

## Outcome

- Added `cargo test -p rizzdb-bench --no-run` to both `scripts/check-closeout.py --pre-push` and
  `.github/workflows/ci.yml` (`fast` job), updating `scripts/tests/check_closeout_test.py`, so
  every `rizzdb-bench` test binary (`capture_bound`, `backfill_memory`, `diff`, `resource`, `slow`,
  `fast`) is compile-checked on push.
- Added `wait_on_node_does_not_deadlock_on_synchronous_before_wait_advance` in
  `crates/rizzdb-txn/tests/fast/row_locks.rs`, using a synchronous `Clock::before_wait` advance
  clock to verify `RowLockTable::wait_on_node` releases `node.state` across `before_wait` (~0.014s).
- Added a fast 1-seed multi-writer crash smoke (`crates/rizzdb-bench/tests/fast.rs::multi_writer_crash_smoke`,
  ~0.12s across 10 tested seeds in debug mode) and wired `--test fast` into the `rizzdb-bench` push
  nextest step in `scripts/check-closeout.py` and `.github/workflows/ci.yml`.
- Verified with `./scripts/check-scripts.py` and `./scripts/check-closeout.py --pre-push` (all 14
  steps passed).

