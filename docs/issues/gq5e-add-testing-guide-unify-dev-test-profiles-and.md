---
id: ISS-gq5e
title: "Add testing guide, unify dev/test profiles, and hit fast-tier closeout budgets"
status: done
priority: P2
depends: []
created: 2026-12-09
closed: 2026-12-09
---

# ISS-gq5e — Add testing guide, unify dev/test profiles, and hit fast-tier closeout budgets

## Goal

Cold `scripts/check-closeout.py --fast` took 506.2 s (8m 26s) and warm took 145.6 s (2m 26s) on a
2-vCPU cloud devbox because:
1. `[profile.dev]` kept full DWARF (`debug = 2`) including on third-party dependencies while
   `[profile.test]` used `debug = "line-tables-only"`, inflating `target/debug` to 4.3 GB and
   forcing double compilation of workspace crates across `doctests` and `nextest`.
2. `[profile.ci]` still ran multi-storage (`lsm`/`column`) oracle sweeps and exhaustive
   bit-flip/crash-at-every-operation/stress tests (73 tests >= 1 s taking 57% of `nextest (ci)`).
3. There was no central testing guide with explicit tier placement rules, warm/cold time budgets,
   or an automatic drift reminder when verification slows down.

When closed:
- `docs/testing.md` documents the test tiers, signal-vs-cost placement matrix, warm/cold target
  budgets, fast-test authoring guidelines, and suggestion-box regression rule, linked from
  `AGENTS.md` and `docs/development-process.md`.
- `Cargo.toml` unifies `[profile.dev]` and `[profile.test]` (`debug = 0`, keeping exact
  `#[track_caller]` panic/assert `file:line:col` and ELF symbol names while allowing
  `CARGO_PROFILE_DEV_DEBUG=line-tables-only` on demand) and keeps non-hot third-party dependencies
  at `opt-level = 0, debug = false` with `opt-level = 2` only on tiny hot runtime/lexer crates.
- `.config/nextest.toml` moves heavy redundant `lsm`/`column` oracle sweeps (keeping `reference`
  in `ci`), heavy proptests/allocator sweeps, and exhaustive crash/bit-flip/stress tests out of
  `[profile.ci]` into `default`/nightly; `rizzdb-demo-shop` (`Scale::Tiny`) and two heavy SQL tests
  are right-sized for fast-tier execution.
- `tests/seed/src/lib.rs` adds `RIZZDB_SEED_CAP`, and `scripts/check-closeout.py` + `ci.yml`
  default `PROPTEST_CASES=32` and `RIZZDB_SEED_CAP=1` on `nextest (ci)` (while `default` / nightly
  runs remain uncapped and `RIZZDB_SEED` overrides the cap).
- `scripts/check-closeout.py` prints a non-blocking budget-drift notice whenever `--pre-push` or
  `--fast` exceeds its warm/cold budget, verified by unit tests and before/after cold+warm timings.

## Outcome

- Added [`docs/testing.md`](../testing.md) (linked from `AGENTS.md` and `docs/development-process.md`)
  covering the 7 test tiers and signal-vs-cost placement matrix, multi-storage oracle rule,
  challenging warm/cold targets (`--pre-push` <= 75 s warm / <= 5.5 min cold; `--fast` <= 85 s warm
  / <= 6.5 min cold on 2 vCPU with `mold`; CI `fast` <= 2 min), fast-tier sampling vs. uncapped
  nightly rules, fast-test authoring guidelines, and the suggestion-box drift guardrail.
- Unified `[profile.dev]` and `[profile.test]` in `Cargo.toml` with `debug = 0`, `[profile.dev.package."*"]`
  `opt-level = 0, debug = false`, and `opt-level = 2` on `roaring`, `crc-fast`, `rand_chacha`,
  `chacha20`, `serde_json`, `proc-macro2`, and `xtask` (avoiding LLVM optimization of large
  cold-path deps such as `rustls`, `proptest`, `ureq`, `regex-syntax`, and `cc`).
- Added `RIZZDB_SEED_CAP` to `tests/seed/src/lib.rs` and wired `PROPTEST_CASES=32` +
  `RIZZDB_SEED_CAP=1` defaults into `scripts/check-closeout.py` (`--pre-push` / `--fast`, never
  overriding explicit caller env vars) and `.github/workflows/ci.yml` (while `default`, full
  closeout, and `nightly.yml` stay uncapped).
- Updated `.config/nextest.toml` `[profile.ci]` to exclude redundant `lsm`/`column` oracle sweeps
  and heavy multi-second randomized/exhaustive tests (still covered by `default`, `differentials`,
  and `nightly.yml`), added `Scale::Tiny` (`320` products, `100` users, `250` orders) for the
  `rizzdb-demo-shop::suite` tests, and right-sized two multi-thousand-row SQL fast tests
  (`ddl_dml` 4,600 -> 750 rows, `ordered_index` 10,000 -> 2,000 rows).
- Scoped `--fast` `doctests` to `--exclude rizzdb-bench` and added non-blocking `budget_warning()`
  with unit tests in `scripts/tests/check_closeout_test.py`.
- Measured on a 2-vCPU cloud devbox with `mold`:
  - `--fast` cold: **506.2 s (8m 26s) -> 377.0 s (6m 17s)** (-26%; **2.6x faster** than pre-`ISS-1ybh` ~994 s);
    `target/debug` footprint **4.3 GB -> 3.3 GB** (1.3 GB with `CARGO_INCREMENTAL=0`).
  - `--fast` warm: **145.6 s (2m 26s) -> 69.0 s (1m 09s)** (**2.1x faster**; `nextest (ci)` 119.7 s -> 54.3 s across 1,473 tests).
  - `--pre-push` warm: **64.6 s (1m 05s)**.
- Verified with `scripts/check-scripts.py` (ruff, shellcheck, all 16 Python test suites),
  `scripts/check-closeout.py --fast` (338.9 s, zero budget warning), and
  `cargo nextest run -p rizzdb-demo-shop --lib` (9/9 passed).
