---
id: ISS-0094
title: "Float aggregates, top-N and join gathers of a columnar scan: profile against DuckDB and close the kernels"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0094 — Float aggregates, top-N and join gathers of a columnar scan: profile against DuckDB and close the kernels

## Goal

- On the simplest columnar scans RizzDB is level with ClickHouse and 3–6 times behind
  DuckDB ([engine comparison](../experiments/engine-comparison.md), column-primary, ms, RizzDB / DuckDB): sum of three columns 24 / 4.8; top 10
  by a column 15 / 3.0; join to 1000 rows with a GROUP BY 31 / 8.1; join to 100k rows 97 / 28.
- When closed: each of these queries is profiled (the query profile, then `perf`) next to
  DuckDB, the issue records where the time goes (batch building, validity, float aggregates
  outside the typed kernel, the top-N's row materialisation, the join's gathers), and the
  costs that are general are removed or filed. Related: ISS-0016 (packed validity, parallel
  execution), ISS-0090.
