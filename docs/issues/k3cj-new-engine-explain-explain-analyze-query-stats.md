---
id: ISS-k3cj
title: "New engine: EXPLAIN, EXPLAIN ANALYZE, query stats and profile counters"
status: in-progress
priority: P1
milestone: MS-0038
depends: []
split-from: ISS-zsh6
created: 2026-12-16
---

# ISS-k3cj — New engine: EXPLAIN, EXPLAIN ANALYZE, query stats and profile counters

## Goal

The new engine reports nothing about how it ran a statement. Running the push suite with
`RIZZDB_ENGINE=new` fails 12 tests, all on what the old engine reports:

- `SqlQueryStats.plan`: the read's one-line summary (`OrderedIndex idx_…`, `RowRangeScan …`,
  `JsonBitmapScan …`).
- `rows_fetched`.
- `EXPLAIN` and `EXPLAIN ANALYZE` text.
- The profile counters of reads (`PointReads`, `ScanRows`, `RowsFetched`) and the
  `Scan`, `PointRead` and `Plan` phases.

The switch (ISS-zsh6) cannot delete the old routes until the new engine reports these itself.

When the issue closes, the new engine produces each of these from its own plan:

- `EXPLAIN` prints the plan as a tree of lines. A table's read is the one the engine would run
  with the statement's parameter values. Reads the old engine also had keep its line format
  (`RowPointLookup`, `RowRangeScan`, `OrderedIndex`, `BitmapScan`, `JsonBitmapScan`,
  `TableScan`), followed by `Filter` for what the read leaves to the filter.
- `EXPLAIN ANALYZE` runs the statement and adds the rows out and the profile.
- `SqlQueryStats` gives the top read's line and the rows it fetched.
- Reads count the same profile counters and phases as the old reader.

## Tests

- `EXPLAIN` of each read kind, with and without a residual filter, on the new engine.
- The 12 tests above pass with `RIZZDB_ENGINE=new`, updated only where the new engine's plan
  is a different, deliberate choice (recorded in `## Outcome`).
