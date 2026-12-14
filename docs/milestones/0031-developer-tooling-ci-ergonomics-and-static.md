---
id: MS-0031
title: "Developer tooling, CI ergonomics, and static guardrails"
status: planned
created: 2026-12-14
---

# MS-0031 — Developer tooling, CI ergonomics, and static guardrails

## Goal

Eliminate recurring developer, CI, and audit friction surfaced across `MS-0028` and `MS-0029` by
tightening static `xtask` guardrails, closeout/ADR checks, Loom test helpers, repeatable baseline
benchmarking, and cloud-devbox CI tooling:

- **Static `xtask` guardrails (`ISS-5qah`, `ISS-v17h`):** Scope the `ADR-0041` hidden-method lint
  so `.cancel` no longer false-positives in `rizzdb-query`, and add an audit lint flagging
  unchunked multi-row `multi_get`/`fetch_rows_columns`/`index_read` loops missing `BudgetGuard` or
  `check_query_cancel()`.
- **Process & test-harness ergonomics (`ISS-dxb5`, `ISS-vbp1`):** Enforce ADR closeout checks in
  `scripts/records.py` (plus backfill `ADR-0030` amendment for `ISS-acg9`), document `SimVfs`'s
  `std::sync::Mutex` interaction with `#[cfg(loom)]`, and provide a shared Loom-safe in-memory
  `Vfs` test helper.
- **Benchmarking & cloud-devbox CI ergonomics (`ISS-steg`, `ISS-yrwr`):** Add an in-repo
  `scripts/bench-smoke.py` with JSON baseline diffing across `oltp-embedded`, `fts-probe`,
  `eshop-analytics`, and `rizzdb-sqlbench`; add `--differentials --build-only`/`--no-build` in
  `scripts/check-closeout.py` and `--workflow nightly.yml` watch support in `scripts/watch-ci.py`.

## Exit criteria

To be finalized with the user before activating `MS-0031`.
