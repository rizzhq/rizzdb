---
id: ISS-3a3a
title: "Add fast release-checked column and crash_loop smoke target to surface nightly-only regressions earlier"
status: planned
priority: P1
milestone: MS-0030
depends: [ISS-fs8r]
created: 2026-12-13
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
