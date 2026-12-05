---
id: ISS-0116
title: "A bulk slice of a columnar scan builds its lists of puts, positions and row ids whether or not they are read"
status: planned
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0104
created: 2026-12-05
---

# ISS-0116 — A bulk slice of a columnar scan builds its lists of puts, positions and row ids whether or not they are read

## Goal

- Split from ISS-0104's goal (its last sentence), not done there: a bulk slice of a
  columnar scan (a clean group read without the merge) builds per-slice lists (`puts`,
  `positions`, the row ids) for every slice, also for a statement that reads only the
  columns' values (an aggregate without row ids). They are part of the scan's cost a row
  once the chunks come from the cache (ISS-0104: three integer columns of 1M rows 9.4 ms,
  DuckDB 3.6).
- When closed: the scan of `SELECT SUM(a), SUM(b), MAX(c)` is profiled after ISS-0117
  (the decode's second test is cut there), the lists are built only when read where that
  is a measurable part, and the issue records the figures before and after
  on the comparison's scan statements.
