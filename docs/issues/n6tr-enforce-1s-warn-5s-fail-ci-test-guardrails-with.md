---
id: ISS-n6tr
title: "Enforce 1s warn / 5s fail CI test guardrails with actionable slow-test report and speed up script unit tests"
status: done
priority: P2
depends: []
created: 2026-12-09
closed: 2026-12-09
---

# ISS-n6tr — Enforce 1s warn / 5s fail CI test guardrails with actionable slow-test report and speed up script unit tests

## Goal

Three remaining testing-feedback gaps allow slow tests to creep in unnoticed:

1. **Loose CI timeout and no actionable post-run summary:** `[profile.ci]` currently warns at `3 s` and terminates at `15 s`, and only emits inline nextest lines without a post-run summary telling the developer or agent *which* tests exceeded the budget or what to do with them, nor an aggregate CI CPU-slot ceiling to prevent gradual drift.
2. **Slow Python script test suite (~42 s):** `scripts/check-scripts.py` runs all 16 `scripts/tests/*_test.py` modules sequentially and many tests spawn full Python subprocesses or run heavy loops (`compare_test.py` ~19 s, `gce_startup_test.py`, `compare_results_test.py` ~3.6 s) where fast in-process unit tests suffice.
3. **Remaining `DatabaseConfig::default()` in `rizzdb-otel`:** six tests in `crates/rizzdb-otel/tests/otel_backend.rs` still use `DatabaseConfig::default()` instead of `DatabaseConfig::embedded()`, paying unnecessary startup overhead on `StdVfs`.

When this issue closes:
- `[profile.ci]` enforces `slow-timeout = { period = "1s", terminate-after = 5 }` and writes JUnit XML (`target/nextest/ci/junit.xml`).
- `scripts/check-closeout.py` prints an actionable post-run slow-test report (listing every test `>= 1.0 s` with concrete remediation guidance: optimize / split / move to `tests/diff` or `tests/slow`) after `nextest (ci)` in `--changed`, `--pre-push`, and `--fast`, and exposes `--check-junit` for CI enforcement of soft/hard aggregate CPU-slot budgets.
- `.github/workflows/ci.yml` runs `scripts/check-closeout.py --check-junit` on every push.
- `scripts/check-scripts.py` runs `*_test.py` modules in parallel and flags modules `>= 1.0 s`; script tests use fast in-process unit tests (keeping subprocess/HTTP smoke coverage only where needed), cutting `scripts/check-scripts.py` wall time dramatically.
- All `crates/rizzdb-otel/tests/otel_backend.rs` tests use `DatabaseConfig::embedded()`.
- `docs/testing.md` and `AGENTS.md` document the `1 s` warn / `5 s` fail guardrails and fast script unit-test rule.

## Outcome

- **CI timeout & actionable post-run slow-test guardrails:**
  - Tightened `.config/nextest.toml` `[profile.ci]` to `slow-timeout = { period = "1s", terminate-after = 5 }` and enabled `[profile.ci.junit]` (`target/nextest/ci/junit.xml`).
  - Added JUnit timing parsing, actionable post-run slow-test reporting (`>= 1.0 s`, advising optimize / split / move to `tests/diff` or `tests/slow`), and `--check-junit` (`--warn-seconds`, `--soft-cpu-seconds`, `--hard-cpu-seconds`) to `scripts/check-closeout.py`, wired automatically into `--changed`, `--pre-push`, `--fast`, and `.github/workflows/ci.yml` (`--warn-seconds 1.0 --soft-cpu-seconds 110 --hard-cpu-seconds 160`).
  - Verified with `scripts/check-closeout.py --fast` (81.8 s wall; `nextest (ci)`: 1476 tests in 53.2 s, 0 terminated at `5 s`, max single test `2.12 s`, total CPU-slot `106.0 s`, 10 tests `>= 1.0 s` reported with actionable guidance) and `scripts/check-closeout.py --changed` (23 affected tests in 5.7 s + `check-scripts.py` in 7.5 s).
- **Fast in-process Python script unit tests & parallel runner:**
  - Parallelized `scripts/check-scripts.py` (`ThreadPoolExecutor(max_workers=os.cpu_count() or 2)`) and added a post-run slow-module note for any `*_test.py` taking `>= 1.0 s`.
  - Converted subprocess-heavy tests in `compare_results_test.py`, `manifest_test.py`, `fetch_run_test.py`, `crash_campaign_test.py`, `gce_startup_test.py`, `demo_measure_test.py`, and `compare_test.py` to fast in-process unit tests (keeping subprocess/HTTP smoke coverage where needed), cached `ssl.create_default_context()` once in `scripts/bench/benchgw.py` instead of reloading the system CA bundle per HTTP request, and scaled down oversized SQLite test fixtures (`DIMS`/`BIG_DIMS`/`MIXED_WRITES`).
  - `scripts/check-scripts.py` dropped from **~42 s → 7.5–7.7 s** (5.5× faster; 13 of 16 test modules `< 0.76 s`).
- **`rizzdb-otel` `StdVfs` speedup:**
  - Switched the remaining 6 `DatabaseConfig::default()` calls in `crates/rizzdb-otel/tests/otel_backend.rs` to `DatabaseConfig::embedded()`; all `otel_backend` tests now finish around `0.18–1.04 s` (0 slow in `--fast` run).
- **Docs:** Updated `docs/testing.md` and `AGENTS.md` with the `1 s` warn / `5 s` fail guardrails, 3-layer drift prevention, `DatabaseConfig::embedded()` guidance, and in-process Python script unit-test rule.
