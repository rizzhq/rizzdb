---
id: ISS-3a3a
title: "Add fast release-checked column and crash_loop smoke target to surface nightly-only regressions earlier"
status: done
priority: P1
milestone: MS-0030
depends: [ISS-fs8r]
created: 2026-12-13
closed: 2026-12-13
---

# ISS-3a3a — Add fast release-checked column and crash_loop smoke target to surface nightly-only regressions earlier

## Goal

Two structural inefficiencies hurt the feedback loop between push CI and `nightly.yml`:

1. **Late regression discovery:** Neither push CI nor `scripts/check-closeout.py --fast` runs
   `release-checked` builds, `RIZZDB_STORAGE=column` suite checks, or `rizzdb-bench::slow` crash
   loops. Regressions in those modes only surface during the ~15-minute `nightly.yml` matrix at
   milestone close (causing four consecutive nightly round-trips at the end of `MS-0028`).
2. **Redundant full-workspace runs in `nightly.yml`:** `full`, `lsm-tiny`, and `storage-column`
   each run the entire `--workspace` (~9–15 min each) even though many crates (`rizzdb-core`,
   `rizzdb-sql`, `rizzdb-http`, `rizzdb-log`, `xtask`, etc.) are independent of `RIZZDB_STORAGE`
   and `RIZZDB_LSM_TINY`.

Scope `storage-column` and `lsm-tiny` in `nightly.yml` to the crates that actually depend on
storage/LSM configuration, and add a fast targeted cross-mode smoke target (e.g.
`scripts/check-closeout.py --nightly-smoke` plus a lightweight CI smoke) covering `release-checked`
`column` and single-seed `crash_loop` checks so nightly-only regressions surface early.

## Behavior

1. **Dynamic storage-dependent crate scoping (`scripts/check-closeout.py`):**
   - Compute `storage_dependent_packages()` from `cargo metadata` as the transitive reverse-dep
     closure of `rizzdb-txn` (the sole crate reading `RIZZDB_STORAGE` and `RIZZDB_LSM_TINY`):
     `rizzdb`, `rizzdb-bench`, `rizzdb-demo-shop`, `rizzdb-query`, `rizzdb-server`, `rizzdb-txn`
     (6 crates instead of all 15, skipping 9 storage-independent crates such as `rizzdb-core`,
     `rizzdb-sql`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-index`, `rizzdb-base`, `rizzdb-model`,
     `rizzdb-seed`, and `xtask`).
   - Add `--lsm-tiny` and `--storage-column` modes (with optional `--cargo-profile <profile>`) to
     `scripts/check-closeout.py` and scope the full closeout plan's `RIZZDB_LSM_TINY=1` and
     `RIZZDB_STORAGE=column` steps to `storage_dependent_packages()`.
   - Update `.github/workflows/nightly.yml` `lsm-tiny` and `storage-column` jobs to invoke
     `scripts/check-closeout.py --lsm-tiny --cargo-profile release-checked` and
     `scripts/check-closeout.py --storage-column --cargo-profile release-checked`.
2. **Fast cross-mode smoke target (`--nightly-smoke` + `ci.yml`):**
   - Add `scripts/check-closeout.py --nightly-smoke` running three fast `--cargo-profile release-checked`
     checks:
     1. Column-primary fast suite (`-p rizzdb-txn -p rizzdb-query -p rizzdb -p rizzdb-server --profile ci`,
        `RIZZDB_STORAGE=column`, `PROPTEST_CASES=32`, `RIZZDB_SEED_CAP=1`).
     2. Tiny-LSM fast suite (`-p rizzdb-txn --test fast --profile ci`, `RIZZDB_LSM_TINY=1`,
        `PROPTEST_CASES=32`, `RIZZDB_SEED_CAP=1`).
     3. Single-seed crash-loop smoke (`-p rizzdb-bench --test slow`, `RIZZDB_SEED_CAP=1`,
        `RIZZDB_CRASH_SEEDS=2`, covering LSM, Column, Async LSM targeted+untargeted, seed repro,
        and multi-writer Reference+LSM+Column crash loops).
   - Add a parallel `nightly-smoke` job to `.github/workflows/ci.yml` running
     `scripts/check-closeout.py --nightly-smoke` on every push to `main`.

## Tests

- Unit tests in `scripts/tests/check_closeout_test.py` verifying `storage_dependent_packages()`,
  `--lsm-tiny`, `--storage-column`, `--nightly-smoke`, `--cargo-profile`, and alignment with
  `.github/workflows/nightly.yml` and `.github/workflows/ci.yml`.
- Local end-to-end execution of `scripts/check-closeout.py --nightly-smoke` and `scripts/check-scripts.py`.
- Hosted push CI (`ci.yml` `nightly-smoke` job) and `nightly.yml` per-job runtime comparison.

## Outcome

Delivered as specified:

- Added `storage_dependent_packages()` in `scripts/check-closeout.py` computing the exact
  reverse-dependency closure of `rizzdb-txn` from `cargo metadata` (`rizzdb`, `rizzdb-bench`,
  `rizzdb-demo-shop`, `rizzdb-query`, `rizzdb-server`, `rizzdb-txn` — skipping 9 storage-independent
  crates).
- Added `--lsm-tiny`, `--storage-column` (with optional `--cargo-profile`), and `--nightly-smoke`
  modes to `scripts/check-closeout.py`, and scoped the full closeout plan's `RIZZDB_LSM_TINY=1` and
  `RIZZDB_STORAGE=column` steps to `storage_dependent_packages()`.
- Wired `.github/workflows/nightly.yml` (`lsm-tiny` and `storage-column`) to call
  `scripts/check-closeout.py --lsm-tiny --cargo-profile release-checked` and
  `--storage-column --cargo-profile release-checked`, and added a parallel `nightly-smoke` job to
  `.github/workflows/ci.yml` running `scripts/check-closeout.py --nightly-smoke` on every push.
- **Verification (local checks):** `scripts/check-scripts.py` green (21/21 modules, 0 slow);
  `scripts/check-closeout.py --nightly-smoke` green on 2-vCPU devbox: column smoke `796/796` passed
  in `18.0 s`, lsm-tiny smoke `299/299` passed in `4.1 s`, crash_loop smoke `5/5` passed in `48.6 s`.
  Hosted push CI (`ci.yml` `nightly-smoke`) pending via `watch-ci.py`; `nightly.yml` before/after
  per-job runtime comparison will be recorded at milestone closeout.
