---
id: ISS-jq9d
title: "Compile-check rizzdb-bench tests and add lock-clock and crash-seed coverage in push CI"
status: planned
priority: P2
depends: []
created: 2026-12-18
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
