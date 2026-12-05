---
id: ISS-0102
title: "A scan of a row-primary table loads and walks every block each time"
status: planned
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0086
created: 2026-12-05
---

# ISS-0102 — A scan of a row-primary table loads and walks every block each time

## Goal

- After ISS-0086 a full scan of a row-primary table of 1M rows and 16 columns takes about
  540 ms whatever it reads (the session's [engine comparison](../experiments/engine-comparison.md):
  the sum of one column 539 ms, SQLite 30 ms, DuckDB 1.5 ms). A profile of `COUNT(*)`: a
  third is the block decode's walk of every value of every row (`skip_row`, for the
  framing check and the cache's size), a tenth the checksum, a sixth the cursor's merge
  with a vector of values per row; the blocks of a table larger than the block cache are
  read, checked and walked again by every scan. The process peaks at 186 MiB (SQLite 26).
- The class: any scan of a row-primary table larger than the block cache.
- When closed, one or more of these, each measured: a scan's block decode does not walk
  the values it does not read (what the walk protects beyond the block's checksum is
  written down first; it is an integrity check, so the decision is recorded in an ADR
  amendment); the cursor builds columns without a vector per row; a column's position in
  a stored row is found without passing the columns before it (a row format change,
  ADR-0015). The comparison's scan class on the row-primary table before and after.
