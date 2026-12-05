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

## Notes

- 2026-12-05, an experiment on commit 8b4b155 (the session, the comparison's 1M-row
  row-primary `facts`, `COUNT(*)`, medians, ms): the lazy block decode without its walk
  of every row's values (`skip_row`) takes 420 against 488. The walk is a framing check
  made before any value is read; 12 % does not pay for giving it up, so that option is
  dropped unless the others leave it as the largest part.
- The profile without the walk (instructions): loading blocks 46 % (the checksum 12 %;
  `read_block_bytes` 11 %, most of it a zeroed buffer that the read then fills; the rest
  of the decode 18 %: keys copied, order checked, a cell per entry), the cursor over
  entries 50 % (`fill_entries`; `Block::value_columns` 6.5 % even when no column is
  read; allocation and release about 15 %).
- So the order to try: the cursor's per-row vectors and the call for zero columns, the
  zeroed read buffer, the decode's per-entry cells; then the row format.
