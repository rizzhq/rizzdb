---
id: ISS-9ae0
title: "Fix CI/closeout parity, add --pre-nightly mode, and use release-checked server in nightly"
status: done
priority: P1
milestone: MS-0031
depends: []
created: 2026-12-19
closed: 2026-12-19
---

# ISS-9ae0 — Fix CI/closeout parity, add --pre-nightly mode, and use release-checked server in nightly

## Goal

Eliminate parity drift between `scripts/check-closeout.py`, `.github/workflows/ci.yml`,
`.github/workflows/nightly.yml`, and `docs/testing.md`, and add a fast local `--pre-nightly` mode:

1. Derive the full-matrix `loom tests` step in `scripts/check-closeout.py` from `LOOM_CRATES` so
   `rizzdb-store` is no longer silently skipped in local closeout runs (and fix `docs/testing.md`).
2. Align `scripts/check-closeout.py` with `ci.yml` and `nightly.yml` (include the quick-scale
   `bench-smoke.py --scale quick --rounds 1 --ignore-timing` self-test in `--pre-push`, unify
   `PER_CRATE_CHECKS` with `nightly.yml`'s `single-crate checks` including `rizzdb-exec` and
   `rizzdb-query`, and enforce 1:1 parity in `scripts/tests/check_closeout_test.py`).
3. Add `scripts/check-closeout.py --pre-nightly` to run the local `--no-fail-fast` slow-tier pass
   plus fast `RIZZDB_STORAGE=column` and `RIZZDB_LSM_TINY=1` sweeps on `rizzdb-query::fast` in one
   command instead of copying a long `nextest` filter from `docs/testing.md`.
4. Build `rizzdb-server` with `--profile release-checked` in `nightly.yml`'s `build-artifacts` job
   so `pg-drivers`, `blackbox`, `pg-compat`, and `orm-compat` exercise the optimized server with
   `debug_assertions` enabled while reusing compiled `release-checked` artifacts.
5. Update `docs/testing.md` (`chunked_memory_bound`, `rizzdb-store` under loom, `--pre-nightly`).

## Outcome

Delivered as specified (local gates: `scripts/check-scripts.py` green across all 26 script test
modules + `ruff` + `shellcheck`, and `scripts/check-closeout.py --pre-push`):

- `scripts/check-closeout.py`: derived the full-matrix `loom tests` command from `LOOM_CRATES`
  (restoring `rizzdb-store`), added the push-CI quick-scale `bench-smoke.py --scale quick --rounds 1
  --ignore-timing` self-test to `pre_push_steps()`, unified `PER_CRATE_CHECKS` with `nightly.yml`
  (adding `rizzdb-exec` and `rizzdb-query`), and added `--pre-nightly` (`--no-fail-fast` slow tier
  plus `rizzdb-query::fast` under `RIZZDB_STORAGE=column` and `RIZZDB_LSM_TINY=1`).
- `.github/workflows/nightly.yml`: switched `build-artifacts` to build `rizzdb-server` with
  `--profile release-checked`, pointed `pg-drivers`, `blackbox`, `pg-compat`, and `orm-compat` at
  `target/release-checked/rizzdb-server`, and synced `single-crate checks` with `PER_CRATE_CHECKS`.
- `scripts/tests/check_closeout_test.py`: added parity assertions covering full-matrix `loom tests`
  vs. `LOOM_CRATES`, `nightly.yml` `loom` & `single-crate checks`, `bench-smoke (quick)` in
  `--pre-push`, `--pre-nightly`, and `release-checked` `rizzdb-server` in `nightly.yml`.
- `docs/testing.md`: documented `chunked_memory_bound`, `rizzdb-store` under Loom,
  `target/release-checked/rizzdb-server`, and `scripts/check-closeout.py --pre-nightly`.

