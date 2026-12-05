---
id: ISS-0101
title: "A DISTINCT aggregate's set is dense for a small span of integers or codes"
status: planned
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0092
created: 2026-12-05
---

# ISS-0101 — A DISTINCT aggregate's set is dense for a small span of integers or codes

## Goal

- A `DISTINCT` aggregate hashes every row's (group, value) pair (ISS-0092): `COUNT(DISTINCT
  x)` over 1M integers of 1000 values takes 11 ms in the session's
  [engine comparison](../experiments/engine-comparison.md), of which the scan is 5 ms
  (DuckDB: 3.9 ms); over a text column of 1000 values 85 ms, most of it the scan's
  dictionaries (ISS-0099).
- The class: a distinct aggregate over a column of few values against many rows.
- When closed: integers within a small span and dictionary codes of one dictionary are
  marked in a dense table per group instead of a hash set, with the same results and the
  same charge to the query's memory; measured before and after.
