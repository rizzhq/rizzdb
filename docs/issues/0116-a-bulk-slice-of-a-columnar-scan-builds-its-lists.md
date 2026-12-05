---
id: ISS-0116
title: "A bulk slice of a columnar scan builds its lists of puts, positions and row ids whether or not they are read"
status: done
closed: 2026-12-05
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

## Behavior

- The class: every columnar scan of groups read in bulk (a clean group wholly visible at the
  snapshot: the usual state of loaded and compacted data), with or without a filter.
- `LsmColumnScan::slice` hands a bulk slice's candidates to `emit_puts` as a run (first put,
  first position, length) and not as two lists of a number a row; a local slice (versions,
  tombstones) still lists its puts and positions. `emit_puts` reads a candidate's put and
  position through `Candidates`, the same for both.
- The same rows, values, row ids and statistics. The row ids stay a list: they are the
  batch's rows for every reader of a scan (the overlay of a transaction's writes, the
  streams' cuts), so not building them is another contract and not part of this.

## Tests

- No new behaviour: the bulk and local slices with no filter, one filter and several, with
  kept rows from none to all, are covered by the `colscan` tests and the differentials
  against the row-primary engine (default and `RIZZDB_STORAGE=column`, default and tiny
  caches), which compare rows, row ids and the scan statistics.

## Outcome

Delivered for the puts and the positions (12 bytes a row no longer written and read); the
row ids stay, as the spec says. The profile after ISS-0117 had the lists at about 6 % of the
sum of three columns; the statements that read fewer values a row gain more.

Measured 2026-12-05 as in ISS-0117 (the session container, 1M rows column-primary, the
median of 9 repeats, the lower of two interleaved runs), before is ISS-0117's binary, ms:

| statement | before | after |
|---|---|---|
| sum of one column | 2.28 | 2.00 |
| sum of two columns and the maximum of a third | 5.75 | 5.51 |
| filter keeping 10 %, a count and a sum | 3.90 | 3.46 |
| filter keeping 50 % | 6.37 | 5.92 |
| two predicates, a count | 6.56 | 6.08 |
| GROUP BY 10 integers | 4.15 | 3.66 |
| GROUP BY 5 texts | 9.00 | 7.97 |
| GROUP BY 1000 texts | 7.21 | 6.42 |
| first 10 by a column | 4.87 | 4.62 |
| GROUP BY 100k integers, first 10; the two joins | 47.6, 11.0, 33.3 | 47.0, 11.2, 33.4 |

The row-primary database is unchanged (within 2 %).

**Gates:** pre-push checks (`nextest --profile ci`: 1420 passed). Full checks: `nextest
--workspace` (1633 passed); doc tests; the differentials in release (129 passed); clippy in
release; rustdoc with all features; `RIZZDB_STORAGE=column` (1633 passed);
`RIZZDB_LSM_TINY=1` (1632 passed, the one failure is
`compact_table_rewrites_flushed_runs_into_larger_row_groups`, known as ISS-0080). Not run:
loom, `check-bench-plain.py`, the per-crate `cargo check`, rustdoc without features,
shellcheck.
