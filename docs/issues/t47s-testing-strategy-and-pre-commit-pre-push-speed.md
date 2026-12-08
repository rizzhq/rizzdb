---
id: ISS-t47s
title: "Testing strategy and pre-commit/pre-push speed audit and redesign"
status: planned
priority: P1
milestone: MS-0018
depends: []
created: 2026-12-08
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

