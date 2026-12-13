---
id: ISS-5xaz
title: "Radically simplify check-closeout.py, push ci.yml, and fast-tier test execution"
status: planned
priority: P1
milestone: MS-0030
depends: [ISS-3a3a]
created: 2026-12-13
---

# ISS-5xaz — Radically simplify check-closeout.py, push ci.yml, and fast-tier test execution

## Goal

The test runner and push CI have accumulated substantial accidental complexity:

- `scripts/check-closeout.py` has grown to **1,200 lines** (+ 528 lines of unit tests) with 9+
  overlapping CLI modes, a custom Python parallel lane scheduler (`split_parallel_static_prefix` /
  `run_parallel_static_lanes`), a custom JUnit XML parser and cold/warm wall-time budget engine
  (`check_junit`, `is_cold_run`, `budget_warning`), a `cargo metadata` reverse-dependency solver
  (`--changed`), a `--from STEP` slicer, and a custom regex parser over `.config/nextest.toml`
  (`differentials_targets`).
- `.github/workflows/ci.yml` duplicates the fast gate logic, runs a `Check CI test timing budgets`
  JUnit wrapper on top of `cargo-nextest`'s native `slow-timeout`, builds a heavy `release-checked`
  `nightly-smoke` job on every push (including 4 skipped `diff`/`slow`/`column_scan` binaries in
  `opt-level = 3`), and compiles 5 skipped integration binaries (`rizzdb-query::diff`,
  `rizzdb-txn::diff`, `rizzdb-txn::slow`, `rizzdb-lsm::diff`, `rizzdb-txn::column_scan` — 35.3 s
  CPU in `dev`) during `nextest --profile ci`.
- Several verification scripts (`scripts/verify-pg-compat.py`, `scripts/crash-campaign.py`,
  `scripts/check-bench-plain.py`) retain stale `Phase N` / `PostgreSQL 16` header docstrings.

Strip this accidental complexity down to a minimal, transparent setup with 1:1 parity between
local pre-push and push CI:

1. **Trim `scripts/check-closeout.py` to `<= 350` lines:**
   - Keep a small, clear CLI: `--pre-push` (1:1 parity with `ci.yml` `fast`), `--differentials`,
     `--lsm-tiny`, `--storage-column`, and default full closeout (plus `--dry-run` and automatic
     `mold`/`lld` detection).
   - Remove the custom Python parallel lane scheduler, JUnit XML/budget parser and cold-run
     heuristics (rely directly on `.config/nextest.toml` `slow-timeout`), `--changed` affected-crate
     graph solver, `--nightly-smoke` mode, `--from STEP` slicer, and the `.config/nextest.toml`
     regex parser (`differentials_targets` — pass simple explicit `--test diff --test column_scan`
     / `--lib` flags for the few known differential crates instead).
2. **Simplify `.github/workflows/ci.yml`:**
   - Remove the `nightly-smoke` job from push CI (keep push CI fast and cheap in `dev`;
     `nightly.yml` already runs `release-checked`, `column`, `lsm-tiny`, and `crash_loop`).
   - Remove the `Check CI test timing budgets` (`--check-junit`) step (native `nextest`
     `slow-timeout` already warns at `1 s` and terminates at `5 s`).
   - Avoid compiling the 5 skipped `diff`/`slow`/`column_scan` integration binaries in
     `[profile.ci]` using simple explicit test target flags (e.g. `--lib --bins --test fast --test
     suite --test sim_pages --test block_charge`) without a `cargo metadata` parser — and verify
     the exact same `[profile.ci]` test count runs before and after (zero dropped tests).
3. **Clean stale docstrings & tests:** remove stale `Phase N` / `PostgreSQL 16` references from
   `scripts/{verify-pg-compat,crash-campaign,check-bench-plain}.py` and trim
   `scripts/tests/check_closeout_test.py` to match the simplified runner (`scripts/check-scripts.py`
   green).

