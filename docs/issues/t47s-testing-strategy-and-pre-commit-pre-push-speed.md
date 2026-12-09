---
id: ISS-t47s
title: "Testing strategy and pre-commit/pre-push speed audit and redesign"
status: done
priority: P1
milestone: MS-0018
depends: []
created: 2026-12-08
closed: 2026-12-09
---

# ISS-t47s — Testing strategy and pre-commit/pre-push speed audit and redesign

## Goal

Pre-commit, pre-push, and issue-close verification currently cost several minutes on every push
(and 10–30+ minutes at closeout), creating drag on iteration speed:
- Every pre-push runs `cargo clippy --workspace --all-targets`, a second full pass
  `cargo clippy --workspace --lib --bins` (forcing Cargo feature-unification churn between
  `testing`-on and `testing`-off builds), `cargo xtask check-disallowed`, `cargo doc --workspace`,
  and `cargo nextest run --workspace --profile ci` (1,540 tests across ~40 integration binaries).
- Test binaries are compiled and linked across many crates even for localized edits, and several
  tests duplicate expensive setup or sit in the wrong tier (`ci` vs. `nightly` vs. `differentials`).
- Some verification checks may overlap or provide little incremental safety relative to their wall-clock
  and disk cost.

Evaluate the **entire testing strategy and pre-commit / pre-push / closeout workflow** end-to-end:
1. **Measure where time actually goes:** Profile wall-clock time of each pre-push and closeout step
   (cold vs. warm incremental edit in `rizzdb-query`, `rizzdb-txn`, `rizzdb-lsm`, `rizzdb-demo-shop`),
   separating compile time, link time, feature-recompilation thrashing, and test execution time.
2. **Audit test pyramid & redundancy:** Identify overlapping tests, slow unit/integration tests in
   `--profile ci`, redundant check steps between pre-push / CI / Nightly, and whether `testing`
   feature invalidation causes unnecessary double rebuilds locally.
3. **Design & apply high-ROI speedups:** Propose (and after user approval for any gate change,
   implement) concrete changes to keep pre-commit / pre-push feedback minimal (ideally tens of
   seconds on incremental edits) while preserving full correctness coverage in CI/Nightly.

When this issue closes:
- End-to-end pre-push and closeout timings are measured before and after on the same host.
- Redundant or misplaced checks/tests are pruned or moved to the right tier with user sign-off.
- Clear, fast pre-commit / pre-push commands and test-writing guidelines are documented in
  `AGENTS.md` and `docs/development-process.md` (coordinated with `ISS-ckp5` and `ISS-2jy4`).

## Outcome

Delivered all six approved levers (`T1`–`T6`):

1. **Integration test binary consolidation (`T1`):** Consolidated **88** separate `tests/*.rs`
   integration test crates into **20** grouped binaries (`tests/fast/main.rs`, `tests/diff/main.rs`,
   `tests/slow/main.rs`, `tests/suite/main.rs`), leaving only the 5 custom-`#[global_allocator]`
   tests (`column_scan`, `block_charge`, `sim_pages`, `backfill_memory`, `capture_bound`),
   `rizzdb-otel::otel_backend`, and standalone release differential `rizzdb-bench::correctness`
   top-level. Total workspace test count is unchanged (**1,759** listed; **135** differential
   tests listed / **133** executed). Updated self-exec test names in
   `crates/rizzdb-txn/tests/fast/dir_lock.rs` and `crates/rizzdb-txn/tests/slow/process_kill.rs`,
   `include_str!` paths in `crates/rizzdb-query/tests/fast/sqllogictest.rs`, and
   `query.proptest-regressions`.
2. **Exclude `rizzdb-bench` from `--profile ci` (`T2`):** `.github/workflows/ci.yml` and
   `scripts/check-closeout.py` now invoke
   `cargo nextest run --workspace --exclude rizzdb-bench --profile ci`, avoiding compiling and
   linking bench targets skipped by the profile (exact same 1,518 `ci` tests).
3. **`xtask check-disallowed` speedups (`T3`):** Added `[profile.dev.package.xtask] opt-level = 2`
   in `Cargo.toml`, deterministic FNV-1a content-hash stamp caching of the `clippy.toml` fixture
   check in `target/xtask-clippy-fixture.stamp` (bypassed via `XTASK_NO_CACHE=1` in CI, Nightly,
   and full closeout), and per-run lexed `Source` caching in `tools/xtask/src/lint.rs` so each
   `.rs` file is tokenized once instead of once per rule.
4. **`ci` test tier cleanup (`T4`):** Replaced unnecessary `Scale::Small` seeding with
   `ensure_schema(&db)` in `rizzdb-demo-shop::suite::http_api` (`memory_endpoint_*` and
   `missing_assets_directory_*`, cutting each from ~6 s to ~1 s). Moved `process_kill` (SIGKILL
   subprocesses) and the 19 heaviest `3.2–6.8 s` randomized/exhaustive oracle tests out of
   `[profile.ci]` into `default`/Nightly (keeping all 1,759 tests in full/Nightly runs; audited
   `.config/nextest.toml` for zero dead concrete filters).
5. **Fast local pre-push loop (`T5`) & optional local linker (`T6`):** Added
   `scripts/check-closeout.py --pre-push` (`fmt`, `clippy --all-targets`, cached `xtask`,
   `records check`, scoped `--profile ci`), while CI `fast` keeps `clippy --lib --bins`,
   `cargo doc --workspace --no-deps`, uncached `xtask`, and `frontend`. Documented consolidated
   test layout, `--pre-push`, and optional `mold`/`lld` env var in `AGENTS.md` and
   `docs/development-process.md`.

### Before vs. after measurements (same 2-vCPU Linux VM, warm cache, 1-line comment edit in `crates/rizzdb-txn/src/lib.rs`)

| Metric | Before (`e0fcd68`) | After (`ISS-t47s`) | Delta |
| --- | --- | --- | --- |
| Integration test crates (`tests/*.rs` / `*/main.rs`) | 88 | 20 | **-77%** |
| Release `differentials` compiled test targets | 27 | 6 | **-78%** |
| `cargo xtask check-disallowed` (local cached) | 17.0 s | 3.68 s | **-78%** |
| `cargo xtask check-disallowed` (`XTASK_NO_CACHE=1`) | 17.0 s | 4.39 s | **-74%** |
| `nextest --profile ci --no-run` (1-line `txn` edit) | 76.1 s | 21.51 s | **-72%** |
| Local pre-push checks + build total | 140.6 s | 47.70 s | **-66%** |
| `nextest --profile ci` test execution (2 vCPU) | 175.8 s (1,540 tests) | 115.87 s (1,518 tests) | **-34%** |
| **End-to-end local pre-push total** | **316.4 s (5m 16s)** | **163.57 s (2m 44s)** | **-48%** |
| Clean `debug` `ci --exclude bench --no-run` `deps` exes | 378 accumulated / 21.19 GiB | 38 files / 1.75 GiB (`target/debug` 4.11 GiB) | clean baseline |
| Clean `release` `differentials --no-run` | 463.4 s / 526.4 MiB | 386.98 s / 410.9 MiB | **-16.5% / -22%** |

### Verification gate

Local checks passed: `scripts/check-closeout.py --pre-push` (1,518/1,518 `ci` tests),
`dir_lock::` (6/6), `process_kill::` (3/3), `rizzdb-demo-shop::suite` (6/6),
`scripts/check-closeout.py --differentials` (133/133 release differentials),
`XTASK_NO_CACHE=1 cargo xtask check-disallowed`, `cargo xtask count-lines`,
`cargo clippy --workspace --lib --bins -- -D warnings`,
`RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`,
`cargo check -p rizzdb --no-default-features --all-targets`, `cargo test --doc --workspace`,
and `CHECK_SCRIPTS_SKIP_SHELLCHECK=1 scripts/check-scripts.py` (shellcheck not run locally;
covered by CI `scripts.yml`). Hosted CI + manual `nightly.yml` dispatched on push.


