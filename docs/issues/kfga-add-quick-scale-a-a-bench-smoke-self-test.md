---
id: ISS-kfga
title: "Add quick-scale A/A bench-smoke self-test against real binaries in CI"
status: planned
priority: P2
depends: []
created: 2026-12-17
---

# ISS-kfga — Add quick-scale A/A bench-smoke self-test against real binaries in CI

## Goal

`scripts/bench-smoke.py`'s plan comparison silently broke on every run (A/A included) once
`EXPLAIN ANALYZE` stopped printing a blank line before `Rows: N`, because its unit tests only feed
hand-written rows rather than running against real binaries.

When this issue closes:
- A quick-scale A/A run of `scripts/bench-smoke.py` against the real built benchmark binaries runs
  in CI (or `scripts/check-scripts.py` / a fast CI step) so output/plan format drift fails
  immediately on push.

