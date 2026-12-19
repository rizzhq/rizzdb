---
id: MS-0031
title: "Developer tooling, CI ergonomics, and static guardrails"
status: done
created: 2026-12-14
closed: 2026-12-19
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

## Outcome

All 7 issues in `MS-0031` are `done` (`17204ae`..`8bd9745`), and every exit criterion is verified:

1. **CI/closeout parity & devbox ergonomics (`ISS-9ae0`, `ISS-yrwr`, `ISS-218m`) — `MET`:**
   - `ISS-9ae0` (`17204ae`): `scripts/check-closeout.py` derives `loom` crates from `LOOM_CRATES`
     (restoring `rizzdb-store`), runs quick `bench-smoke.py` self-test in `--pre-push`, unifies
     `PER_CRATE_CHECKS` with `nightly.yml` (adding `rizzdb-exec` and `rizzdb-query`), adds
     `--pre-nightly` (verified warm in `139.9 s`), updates `docs/testing.md`, and switches
     `nightly.yml` `build-artifacts` `rizzdb-server` to `--profile release-checked` (consumed by
     `pg-drivers`, `blackbox`, `pg-compat`, and `orm-compat`), with parity tests in
     `scripts/tests/check_closeout_test.py`.
   - `ISS-yrwr` (`c357500`): Added `--build-only` / `--no-build` archive split for
     `scripts/check-closeout.py --differentials` and `--workflow` / `--run-id` watch modes with
     per-job status tables in `scripts/watch-ci.py` (used directly to monitor the `nightly.yml`
     closeout run `50500894817`), with unit tests in `scripts/tests/watch_ci_test.py` and
     `scripts/tests/check_closeout_test.py`.
   - `ISS-218m` (`30abd9f`): Added `pinned_wide_rows_smoke` to
     `crates/rizzdb-bench/tests/resource/main.rs` (`Lsm` + `Column` over a 12 MiB wide-row table
     under a hard 9 MiB `CountingAlloc` cap, running in `1.74 s` debug) and wired it 1:1 into
     `--pre-push`, push `ci.yml`, and `scripts/tests/check_closeout_test.py`.
2. **Static guardrails & records (`ISS-5qah`, `ISS-dxb5`) — `MET`:**
   - `ISS-5qah` (`63bb474`): Split `tools/xtask/src/lint.rs` (2,272 lines) into focused modules
     under `tools/xtask/src/lint/` (`mod.rs`, `query_rules.rs`, `safety_rules.rs`, `deps_rules.rs`,
     `runner.rs`, `tests.rs`) and narrowed the `ADR-0041` `.cancel` / `::cancel` rule to require a
     call while permitting query-layer cancel types/receivers, with fixture and unit tests
     (`cargo test -p xtask` 20/20, uncached `cargo xtask check-disallowed` passing).
   - `ISS-dxb5` (`1927a7c`): Amended `ADR-0030` for `ISS-acg9` (and verified `ISS-d4xj`/`ISS-htvw`
     needed no ADR), tightened `scripts/records.py issue close` to require a linked `ADR-NNNN` or
     explicit `--no-adr "<reason>"` when structural paths change, added unit tests in
     `scripts/tests/records_test.py`, and verified `scripts/records.py check` (638 records, 0
     errors).
3. **Test harness & doc-parity guardrails (`ISS-vbp1`, `ISS-n68q`) — `MET`:**
   - `ISS-vbp1` (`c170109`): Documented `SimVfs`'s `std::sync::Mutex` interaction with
     `#[cfg(loom)]` in `crates/rizzdb-log/src/sim.rs` and `docs/testing.md`, and added shared
     Loom-instrumented `rizzdb_log::testing::LoomVfs` in `crates/rizzdb-log/src/testing/mem_vfs.rs`
     verified under `RUSTFLAGS="--cfg loom -D warnings"` (5/5 models passing in `0.03 s`).
   - `ISS-n68q` (`8bd9745`): Added live `[profile.ci]` test
     `crates/rizzdb-server/tests/suite/sqlstate_doc_parity.rs` (`0.067 s`) asserting every
     `(table row, SQLSTATE)` pair and every prose SQLSTATE in `docs/postgresql-compatibility.md`
     against `rizzdb-server` over `pgwire`; caught and fixed stale doc drift on the
     `SELECT ... FOR UPDATE / FOR SHARE` row (`Planned` / `42601` -> `Supported` / `55P03`,
     `40P01`, `40001`).
4. **Verification gate — `MET`:**
   - `scripts/check-scripts.py`: all 26 Python test modules + `ruff` + `shellcheck` green.
   - `scripts/records.py check`: 638 ok, 0 errors.
   - `scripts/check-closeout.py --pre-push`: 17/17 passed on `8bd9745` (`157.0 s`).
   - `scripts/check-closeout.py --pre-nightly`: 3/3 passed on `8bd9745` (`139.9 s` warm).
   - Push workflows on `8bd9745`: `CI` (`50500873037`), `Deploy demo` (`50501224464`), and `Records`
     (`50500873036`) all green (`Scripts` last touched at `1927a7c`, `50499368993`, green).
   - Hosted `nightly.yml` closeout on `8bd9745` (`50500894817`): **13/13 jobs green** (`build-artifacts`
     `9m21s`, `full` `14m54s`, `lsm-tiny` `5m45s`, `storage-column` `4m50s`, `differentials` `3m46s`,
     `fuzz-smoke` `3m46s`, `blackbox` `2m47s`, `ltm-oracle` `2m05s`, `orm-compat` `1m03s`,
     `macos-smoke` `55s`, `pg-compat` `39s`, `pg-drivers` `34s`, `macos-smoke-retry` skipped).

## Retrospective

- **What went well:**
  - Every single issue landed cleanly on the first push to `main` with zero CI round-trips or
    regressions, and dogfooding our own `MS-0031` deliverables immediately paid off:
    `sqlstate_doc_parity` caught genuine stale doc drift in `docs/postgresql-compatibility.md` on
    its very first inspection, `watch-ci.py --run-id` monitored the `nightly.yml` closeout with a
    readable per-job table, and `release-checked` `rizzdb-server` passed `blackbox`, `pg-drivers`,
    `pg-compat`, and `orm-compat` with zero assertion failures.
  - Modularizing `tools/xtask/src/lint.rs` into 6 focused files makes adding `MS-0033` and future
    architectural guardrails much easier to review and maintain.
- **Friction observed & logged to `docs/suggestions.md` (3 open entries for triage):**
  - `ISS-5qah`: `rizzdb::suite` `sql_compact_after_multiple_checkpoints_and_middle_update_preserves_manifest_{row,column}`
    hit the 5 s `[profile.ci]` timeout (`5.01 s`, `5.04 s`) under full-workspace `StdVfs` contention
    during `--pre-push`.
  - `ISS-9ae0`: Cold `--pre-nightly` on a 2-vCPU cloud devbox spent `9m 13s` compiling
    `release-checked` and hit the 600 s hosted command cap during step 1/3 (`33/149` slow tests),
    requiring a second run (`139.9 s` warm).
  - `ISS-218m`: Direct `cargo`/`nextest` calls without `check-closeout.py`'s auto-detected `mold`
    `RUSTFLAGS` invalidate the warm `target/` cache and force full workspace rebuilds on cloud
    devboxes.

