---
id: MS-0031
title: "Developer tooling, CI ergonomics, and static guardrails"
status: active
created: 2026-12-14
---

# MS-0031 — Developer tooling, CI ergonomics, and static guardrails

## Goal

Eliminate recurring developer, CI, and verification friction by fixing CI/closeout parity drift,
hardening static `xtask` guardrails, adding fast local pre-nightly and resource smoke checks,
tightening ADR closeout enforcement, and closing test-harness/doc-parity gaps:

- **CI/closeout parity & `--pre-nightly` (`ISS-9ae0`):** derive local `loom` runs from
  `LOOM_CRATES` (restoring `rizzdb-store`), unify `check-closeout.py` with `ci.yml` (`bench-smoke`
  quick self-test) and `nightly.yml` (`PER_CRATE_CHECKS`, `release-checked` `rizzdb-server`
  artifact), add `--pre-nightly`, and align `docs/testing.md`.
- **Cloud-devbox CI ergonomics (`ISS-yrwr`):** add `--build-only` / `--no-build` for
  `scripts/check-closeout.py --differentials` and `--workflow` / `--run-id` watch mode with
  per-job summaries in `scripts/watch-ci.py`.
- **Fast WideRows resource smoke (`ISS-218m`):** run a `< 5 s` pinned `WideRows` resource-oracle
  smoke check (`Lsm` + `Column`) in `--pre-push` and push `ci.yml` with parity tests.
- **Static `xtask` guardrails & modularization (`ISS-5qah`):** scope the `ADR-0041` `.cancel`
  lint to `rizzdb-txn` receivers without false positives in query-layer code, add fixture tests,
  and split `tools/xtask/src/lint.rs` into focused per-domain modules.
- **Records & ADR enforcement (`ISS-dxb5`):** enforce ADR closeout checks in
  `scripts/records.py issue close` (requiring a linked `ADR-NNNN` or explicit `--no-adr "<reason>"`
  when architectural paths change) and backfill the `ADR-0030` amendment for `ISS-acg9` (plus
  verify `ISS-d4xj`/`ISS-htvw`).
- **Loom-safe VFS helper (`ISS-vbp1`):** document `SimVfs`'s `std::sync::Mutex` interaction with
  `#[cfg(loom)]` in `docs/testing.md` and provide a shared Loom-instrumented in-memory `Vfs` test
  helper.
- **SQLSTATE doc parity (`ISS-n68q`):** verify every SQLSTATE named in
  `docs/postgresql-compatibility.md` against the server in `[profile.ci]`.

## Exit criteria

1. **CI/closeout parity & devbox ergonomics (`ISS-9ae0`, `ISS-yrwr`, `ISS-218m`):**
   - `scripts/check-closeout.py` derives `loom` crates from `LOOM_CRATES` (including
     `rizzdb-store`), stays 1:1 with `ci.yml` and `nightly.yml` (verified by
     `scripts/tests/check_closeout_test.py`), supports `--pre-nightly` and
     `--differentials --build-only` / `--no-build`, and `nightly.yml` builds `rizzdb-server` with
     `--profile release-checked`.
   - `scripts/watch-ci.py` supports `--workflow <name>` and `--run-id <id>` with per-job status
     summaries and unit tests in `scripts/tests/watch_ci_test.py`.
   - A pinned `WideRows` resource smoke check (`Lsm` + `Column`) runs in `--pre-push` and push
     `ci.yml` in `< 5 s` with parity verified in `check_closeout_test.py`.
2. **Static guardrails & records (`ISS-5qah`, `ISS-dxb5`):**
   - `cargo xtask check-disallowed` narrows the `ADR-0041` `.cancel` lint cleanly (fixture
     regression tests passing) and `tools/xtask/src/lint/` is modularized without losing any check.
   - `scripts/records.py issue close` enforces a linked `ADR-NNNN` or explicit `--no-adr "<reason>"`
     on architectural paths, `ADR-0030` is amended for `ISS-acg9` (and `ISS-d4xj`/`ISS-htvw`
     verified), and `scripts/records.py check` passes with 0 errors.
3. **Test harness & doc-parity guardrails (`ISS-vbp1`, `ISS-n68q`):**
   - `docs/testing.md` documents `SimVfs` under `#[cfg(loom)]` and the shared Loom-safe in-memory
     `Vfs` helper compiles and passes under `RUSTFLAGS="--cfg loom"`.
   - A `[profile.ci]` test verifies every SQLSTATE listed in `docs/postgresql-compatibility.md`
     against `rizzdb-server` with zero mismatches.
4. **Verification gate:**
   - Green `scripts/check-scripts.py`, `scripts/check-closeout.py --pre-push`,
     `scripts/records.py check`, push `ci.yml` + `scripts.yml`, and a full green `nightly.yml` run
     on the milestone-closing commit.

## Protocol

- Every `scripts/` change runs `scripts/check-scripts.py` (unit tests + `ruff`).
- Every issue closes through `scripts/check-closeout.py --pre-push`, push to `main`, and
  background `scripts/watch-ci.py` (plus `--cfg loom` verification on `ISS-vbp1`).
- At milestone close, transition to `in-review` and run full hosted `nightly.yml` on the closing
  commit (watched with the new `scripts/watch-ci.py --workflow nightly.yml`). No performance A/B
  is required because `MS-0031` does not modify production hot paths.
