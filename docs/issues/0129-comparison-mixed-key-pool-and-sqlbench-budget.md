---
id: ISS-0129
title: "Comparison mixed key pool and sqlbench budget break"
status: done
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0095
created: 2026-12-06
closed: 2026-12-06
---

# ISS-0129 — Comparison mixed key pool and sqlbench budget break

## Goal

- In `scripts/bench/compare/compare.py`, the `mixed` class generated only `n = 32` keys for
  its 3-second read loops (`repeats = 100_000`), causing point and range reads to wrap over
  the same 32 hot cached keys thousands of times.
- In `crates/rizzdb-bench/src/bin/sqlbench.rs`, `run_query` used `continue` instead of
  `break` once a measured query exceeded `budget_ms`, spinning through the remaining loop
  iterations before signaling `stop` to the background writer thread.

## Outcome

- Widened `mixed` key pool in `scripts/bench/compare/compare.py` from `n = 32` to `n = 2048`
  and added a guard in `scripts/tests/compare_test.py`.
- Updated `run_query` in `crates/rizzdb-bench/src/bin/sqlbench.rs` to `break` immediately
  once `measured && over`, matching `compare.py::run_queries`.
