---
id: ISS-0085
title: "A synthetic benchmark compares RizzDB with DuckDB, SQLite and ClickHouse on the same data and queries"
status: in-progress
priority: P1
milestone: MS-0006
depends: []
created: 2026-12-04
---

# ISS-0085 — A synthetic benchmark compares RizzDB with DuckDB, SQLite and ClickHouse on the same data and queries

## Goal

- The comparisons so far were one-off: the demo's data and three of its queries against
  DuckDB (ISS-0067), then thirteen queries timed through the demo's HTTP server against
  in-process DuckDB and SQLite, with no check that the engines returned the same rows
  (2026-12-04, the session). They showed RizzDB 3-25 times behind DuckDB on analytic scans and
  5-8 times ahead on serving queries, but they cannot be repeated or extended.
- When closed: one script generates synthetic data, loads it into RizzDB (row-primary and
  column-primary tables), DuckDB, SQLite and ClickHouse, runs the same queries on each under
  the same conditions and reports the times with the ratio to the best engine. It runs in the
  session and as a Cloud Run job (1 vCPU, 512 MiB, each task a fresh instance). Its first
  results are in MS-0006's file, with an analysis of the largest gaps: what the reference does,
  what it would take in RizzDB, and an issue for each.

This issue covers reads and operation figures. Writes and a mixed read/write load are a
second step (a follow-up issue).

## Behavior

- **Data.** Generated from a seed by the script (not the demo's): `facts` (1M rows by
  default: integer keys of low, medium and high cardinality, amounts, a timestamp, a boolean,
  text columns of 5, 1000 and near-unique values, and padding columns so that the row is
  wide), `dims` (1000 rows) and `big_dims` (100k rows). Written once as CSV; every engine
  loads the same files.
- **Engines.** RizzDB twice (tables row-primary, the default, and column-primary), DuckDB,
  SQLite, ClickHouse (chDB, MergeTree ordered by the primary key). All embedded in a process,
  no network: RizzDB through `sqlbench`, a binary of `rizzdb-bench` that loads CSV files and
  runs a list of queries on the embedded `Database`; the others through their Python
  packages. Every engine gets the primary keys and the same secondary indexes where it has
  them (DuckDB and ClickHouse rely on their zone maps and ordering instead: noted in the
  report).
- **Conditions.** One thread per query, the same memory limit where the engine has one, the
  database built before the measurement (loaded, checkpointed, compacted, indexes ready).
  A time covers the statement from its text to all its rows in the caller's memory.
- **Queries.** Three classes, each query plain SQL every engine parses (a dialect variant only
  where needed, listed in the script):
  - *scan*: aggregates over one and several columns, filters of 0.01 % to 50 % selectivity,
    GROUP BY of few, 1000 and 100k groups on integer and text keys, `LIKE`, top-N, a join to a
    small and to a large table, COUNT DISTINCT;
  - *serving*: a row by primary key, an indexed equality with a limit, an indexed range with a
    limit, a filter with an ordered limit, a join by key, an IN list of keys; each repeat uses
    another key;
  - *operation*: the time to open the database, the first query of a fresh process (one scan,
    one point read), the size on disk, the peak resident memory.
- **Checks.** Every query's rows are compared across the engines (sorted, numbers rounded to
  six significant digits). A query whose rows differ, or that an engine cannot run, is
  reported as such and has no time.
- **Report.** JSON with every reading; a table per class with the median per engine and the
  ratio to the fastest. Warm = the median of the repeats after two unmeasured runs.
- **Cloud Run job.** The image holds the databases built at image build; a task runs one
  engine and one class in a fresh instance and logs its result lines; launched through the
  bench gateway as the first-request job (`docs/bench-gcp.md`).

## Tests

- `scripts/tests/`: the generator is deterministic for a seed and its columns have the stated
  cardinalities; the result comparison (order, float rounding, a differing row is caught); the
  report's medians and ratios; the task-to-mode mapping.
- `sqlbench`: a unit test loads a small CSV and runs queries, with the rows and the counts
  it reports.
- The whole comparison at a small scale (10k rows) in the session, all engines, every query
  either agreeing or reported.
