---
id: ISS-k3cj
title: "New engine: EXPLAIN, EXPLAIN ANALYZE, query stats and profile counters"
status: done
priority: P1
milestone: MS-0038
depends: []
split-from: ISS-zsh6
created: 2026-12-16
adrs: [ADR-0086]
closed: 2026-12-16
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

## Outcome

The new engine reports how it runs a statement from its own plan (ADR-0086):

- **`EXPLAIN`.** `Prepared::explain` prints the plan as indented lines (`Limit`, `Sort`,
  `Project`/`HashAggregate`, `Filter`, `Join`, `Union`, `SubPlan`) with each table's read chosen
  for the parameter values, under the old engine's names where the read is the same
  (`RowPointLookup`, `RowRangeScan`, `OrderedIndex`/`OrderedIndexIn`, `BitmapScan`,
  `JsonBitmapScan`, `FtsIndexScan … top_k= ties=`, `TableColumnsScan`). Key bounds print as the
  values they encode (`Key::decode_index_prefix` decodes an index bound). With
  `RIZZDB_ENGINE=new`, `EXPLAIN` of a covered `SELECT` prints it.
- **`EXPLAIN ANALYZE`** runs the statement on the new engine when it covers it and prints its
  plan, `Rows: n` and the profile.
- **Query stats.** A routed statement under `execute_sql_query_with_stats` records its first read
  line as `plan` and the run's `RowsFetched` as `rows_fetched`.
- **Profile.** Reads count `ScanRows`, `RowsFetched` and `PointReads` and time the `scan`,
  `point_read` and `ordered_read` phases; aggregation times `aggregate` and counts
  `AggregateRows`; routed planning times `plan`.

Tests: `explain_names_each_read_and_what_the_filter_leaves` (`rizzdb-exec`) covers every read
kind with and without a residual filter, a join and an aggregate. Of the 12 tests in `## Goal`,
6 pass with `RIZZDB_ENGINE=new`; routing `EXPLAIN` exposed 9 more that assert plan shapes. Two
tests were restated for deliberate differences that hold on both engines:
`in_list_on_the_primary_key_reads_by_key` (the new engine's `Filter` is the whole filter, which it
re-checks on a read that does not answer it) and
`decimal_arithmetic_numeric_coercion_operators_and_date_functions` (a whole-table read is
`TableColumnsScan`). The 15 left (plus the differential's own routing test) assert plans the new
engine does not make; they moved to ISS-1rk4, on which ISS-zsh6 now depends:

- **12 tests pass with `RIZZDB_ENGINE=new`: NOT MET** (6 of 12; the other 6 in ISS-1rk4).
- **`EXPLAIN` of each read kind: MET.**

Found on the way and moved to ISS-1rk4: `Txn::table_rows_estimate` leaves memtables out, so an
unflushed table costs every read 0 and scans; counting them fixes the plan but moves the
differential's shadow run into the measured statement's pool and index counters.

Checks: pre-push 12/12 (19,049 compared; compat smoke skipped, no PostgreSQL 19 here); release
differentials 356/356 (17,224 compared); `RIZZDB_ENGINE=new` push suite 1,648/1,664, the 16
failures listed above.
