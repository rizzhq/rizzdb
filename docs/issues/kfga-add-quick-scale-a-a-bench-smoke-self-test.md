---
id: ISS-kfga
title: "Add quick-scale A/A bench-smoke self-test against real binaries in CI"
status: done
priority: P2
depends: []
created: 2026-12-17
closed: 2026-12-17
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

## Outcome

- Added `--ignore-timing` to `scripts/bench-smoke.py` (enforcing exact metric-set, `explain_*`
  plan, and row-digest parity while ignoring shared-host CPU jitter) and rejected empty
  `EXPLAIN` plans in `sql_metrics`.
- Added a push CI step in `.github/workflows/ci.yml` that builds `rizzdb-experiment` and
  `rizzdb-sqlbench` and runs `scripts/bench-smoke.py --scale quick --rounds 1 --ignore-timing`
  A/A against `target/debug`.
- Added unit tests in `scripts/tests/bench_smoke_test.py` and verified both
  `scripts/check-scripts.py` (26/26 + `shellcheck`) and the live quick-scale A/A self-test
  (`bench-smoke: self-test ok (metrics, plans, and row digests match)`).


