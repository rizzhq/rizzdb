---
id: ISS-5xaz
title: "Skip compiling unexecuted diff/slow/column_scan test binaries in ci and nightly-smoke nextest runs"
status: planned
priority: P2
milestone: MS-0030
depends: [ISS-3a3a]
created: 2026-12-13
---

# ISS-5xaz — Skip compiling unexecuted diff/slow/column_scan test binaries in ci and nightly-smoke nextest runs

## Goal

`default-filter` in `.config/nextest.toml` filters tests at runtime, not at Cargo build time. As a
result, both `[profile.ci]` and `--nightly-smoke` compile and link integration test binaries from
which zero tests are executed:

1. **`nightly-smoke` (`scripts/check-closeout.py --nightly-smoke`, running on every push in
   `ci.yml`):** Step 1 runs `cargo nextest run -p rizzdb-txn -p rizzdb-query -p rizzdb
   -p rizzdb-server --cargo-profile release-checked --profile ci` without target scoping, so Cargo
   compiles and optimizes 4 large integration test binaries in `release-checked` (`opt-level = 3`)
   that `[profile.ci]` skips completely: `rizzdb-query::diff`, `rizzdb-txn::diff`,
   `rizzdb-txn::slow`, and `rizzdb-txn::column_scan`.
2. **Fast push gate (`CI_NEXTEST_CMD` in `scripts/check-closeout.py` and `ci.yml` `fast` job):**
   `cargo nextest run --workspace --exclude rizzdb-bench --profile ci` compiles and links 5
   integration test binaries that `[profile.ci]` skips completely: `rizzdb-query::diff` (15.0 s
   CPU in `dev`), `rizzdb-txn::diff` (9.6 s), `rizzdb-txn::slow` (4.2 s), `rizzdb-lsm::diff`
   (4.1 s), and `rizzdb-txn::column_scan` (2.5 s) — **35.3 s CPU** of wasted compilation in `dev`
   and repeated rebuilds whenever `rizzdb-txn` or `rizzdb-query` changes.

Eliminate compilation of unexecuted test binaries in both paths:

1. Resolve the active `ci`-profile test targets dynamically from `cargo metadata` (analogous to
   `differentials_targets()` in `scripts/check-closeout.py`) — keeping `--lib` and all non-`diff` /
   non-`slow` / non-`column_scan` integration test binaries (and `--bins` if any bin has unit tests)
   while excluding `diff`, `slow`, and `column_scan` binaries from the `cargo nextest` build
   invocation.
2. Apply the scoped target list to both `nightly_smoke_steps()` step 1 (`release-checked` column
   smoke) and `ci_nextest_cmd()` (used by `--pre-push`, `--fast`, `--changed`, and `.github/workflows/ci.yml`
   via `scripts/check-closeout.py` or equivalent explicit target helper), while preserving
   workspace feature unification (`--workspace --exclude rizzdb-bench`) so `testing` features stay
   unified and `cargo clippy --workspace --all-targets` continues checking `diff`/`slow`/`column_scan`.
3. Add unit tests in `scripts/tests/check_closeout_test.py` asserting that neither `nightly-smoke`
   step 1 nor `ci` nextest compiles `diff`, `slow`, or `column_scan`, and verify that the exact
   same set of tests executes in `[profile.ci]` before and after (zero dropped tests).

