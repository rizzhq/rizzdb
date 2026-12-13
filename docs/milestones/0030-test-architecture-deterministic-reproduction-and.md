---
id: MS-0030
title: "Test architecture, deterministic reproduction, and CI consolidation"
status: active
created: 2026-12-13
---

# MS-0030 — Test architecture, deterministic reproduction, and CI consolidation

## Goal

Replace the organically grown patchwork of test profiles, hand-maintained regex filters, duplicated
workflows, and ad-hoc verification scripts with a clean, fast, deterministic three-tier test and CI
architecture ahead of `MS-0029`:

1. **Structural tier model & deduplicated CI (`ISS-fs8r`):** replace the 25-line hand-maintained
   `[profile.differentials]` regex in `.config/nextest.toml` with structural tier placement
   (`tests/fast`, `tests/suite`, `tests/diff`, `tests/slow`), remove workflow duplication
   (`pg-drivers.yml` vs. `nightly.yml`), and clean legacy comments out of `.config/nextest.toml`
   and `.github/workflows/`.
2. **100% reliable `RIZZDB_SEED=` reproduction (`ISS-mag3`):** fix `async_crash_loops` and audit
   all `seed::env_seed().is_none()` guards across the workspace so every printed `RIZZDB_SEED=`
   reproduce command deterministically executes the failing branch.
3. **Scoped `nightly.yml` matrix & early cross-mode smoke (`ISS-3a3a`):** scope `storage-column`
   and `lsm-tiny` jobs in `nightly.yml` to storage/LSM-dependent crates instead of re-running the
   entire workspace 3×, and add a fast `release-checked` + `column` + 1-seed `crash_loop` smoke
   gate so nightly-only regressions surface early rather than at milestone close.
4. **Fast push gate back under budget (`ISS-kfde`):** trim or re-tier all 18 tests `>= 1.0 s` in
   `[profile.ci]` so warm `scripts/check-closeout.py --pre-push` runs well under `65 s` (zero tests
   `>= 1.0 s`).
5. **Adversarial black-box regression & CPU-speed-independent tests (`ISS-n7jd`):** promote
   high-signal adversarial checks (server liveness/limits, `pgwire` fuzz, DDL crash atomicity,
   `UNIQUE` backfill race) into maintained regression suites and audit wall-clock/timeout tests so
   they cannot race memory budgets or fast CI CPUs.
6. **Unified test & CI CLI tooling, docs & agent instructions (`ISS-j2c4`):** expose a coherent
   tier/verification CLI in `scripts/check-closeout.py`, add `--run` / `--nightly` watch mode to
   `scripts/watch-ci.py`, add `--goal-file` to `scripts/records.py issue new`, and synchronize
   `AGENTS.md`, `docs/development-process.md`, `docs/testing.md`, and `README.md` so agent
   instructions and living docs accurately reflect the unified tiers, workflows, and commands.
7. **Shared compiled artifacts in `nightly.yml` (`ISS-d78s`):** eliminate 3× duplicate
   `release-checked` builds across `full`/`lsm-tiny`/`storage-column` via `cargo nextest archive`
   and 3× duplicate `rizzdb-server` builds across `pg-drivers`/`pg-compat`/`orm-compat` via a
   shared binary artifact.
8. **Target-scoped `[profile.ci]` and `nightly-smoke` builds (`ISS-5xaz`):** resolve active test
   targets dynamically so `ci` and `release-checked` `nightly-smoke` runs stop compiling and
   linking skipped `diff`, `slow`, and `column_scan` integration binaries.

## Exit criteria

1. **All 8 issues `done` (`ISS-fs8r`, `ISS-mag3`, `ISS-3a3a`, `ISS-kfde`, `ISS-n7jd`, `ISS-j2c4`,
   `ISS-d78s`, `ISS-5xaz`)** with unit tests for every script change (`scripts/check-scripts.py`
   green).
2. **Structural profiles & zero workflow duplication:** `.config/nextest.toml` uses structural
   filters with zero per-test name lists in `[profile.differentials]`, and no CI job runs the same
   suite redundantly across push and nightly without an explicit scope difference.
3. **Deterministic seed reproduction:** every `seed::env_seed().is_none()` site across the
   workspace is audited/fixed and covered by a regression check proving `RIZZDB_SEED=` reproduces
   both targeted and untargeted branches.
4. **Measured speed & matrix budgets:**
   - Warm `scripts/check-closeout.py --pre-push` `<= 65 s` on 2-vCPU cloud devbox with **0 tests
     `>= 1.0 s`** in `[profile.ci]`.
   - Hosted `nightly.yml` `storage-column` and `lsm-tiny` run only storage/LSM-dependent packages
     (no redundant runs of storage-independent crates), and the new cross-mode smoke target passes
     locally and in CI.
5. **Aligned documentation & agent instructions:** `AGENTS.md`, `docs/development-process.md`,
   `docs/testing.md`, and `README.md` match the new test tiers, CI workflows, and unified CLI with
   zero stale or contradictory commands or legacy phase/decision-log references.
6. **Green closeout & triage:** Push CI green on every commit, full `nightly.yml` green on the
   milestone-closing commit, and `docs/suggestions.md` audited and triaged before close.

## Protocol

- Verify Rust test changes with `scripts/check-closeout.py --pre-push` (and targeted
  `--cargo-profile release-checked` / `RIZZDB_STORAGE=column` / `RIZZDB_LSM_TINY=1` runs) and
  Python tooling changes with `scripts/check-scripts.py`.
- Measure warm `--pre-push` wall-time and JUnit `>= 1.0 s` counts before and after `ISS-kfde`,
  and compare `nightly.yml` per-job runtimes before and after `ISS-3a3a`.
- Run a full `nightly.yml` matrix on the milestone-closing commit before moving `MS-0030` to
  `in-review`.

## Scope

**In scope:** `.config/nextest.toml`, `.github/workflows/` (`ci.yml`, `nightly.yml`,
`pg-drivers.yml`, `crash-campaign.yml`), test placement & fixtures across `crates/*/tests/`,
`tests/seed`, `scripts/{check-closeout,watch-ci,records,verify-*}.py`, and living docs / agent
instructions (`AGENTS.md`, `docs/development-process.md`, `docs/testing.md`, `README.md`).

**Out of scope:** Engine architecture refactors (`MS-0029`), new SQL features (`MS-0023`), GCP
deployment ops (`MS-0024`), and analytical scaling (`MS-0010`).
