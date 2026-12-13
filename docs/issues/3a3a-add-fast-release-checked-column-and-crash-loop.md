---
id: ISS-3a3a
title: "Add fast release-checked column and crash_loop smoke target to surface nightly-only regressions earlier"
status: planned
priority: P2
depends: []
created: 2026-12-13
---

# ISS-3a3a — Add fast release-checked column and crash_loop smoke target to surface nightly-only regressions earlier

## Goal

Several regressions only surface in the ~15-minute `nightly.yml` matrix (`full`, `storage-column`,
`lsm-tiny`, `differentials`) because neither push CI nor `scripts/check-closeout.py --fast` runs
`release-checked` builds, `RIZZDB_STORAGE=column` suite checks, or `rizzdb-bench::slow` crash
loops. During `MS-0028` closeout this caused four consecutive ~15-minute `nightly.yml` round-trips
(SWAR `find_bytes` borrow false positive in `differentials`, re-entrant `gc()` + reopened online
unique index fencing in `crash_loop`, and a CPU-speed-sensitive `statement_timeout` vs. memory-cap
race in `storage-column`).

Add a fast targeted smoke option (e.g. `scripts/check-closeout.py --nightly-smoke` and/or a
lightweight `RIZZDB_STORAGE=column` + single-seed `crash_loop` check) so `release-checked`,
column-storage, and crash-loop regressions can be caught locally or in push CI before milestone
closeout.
