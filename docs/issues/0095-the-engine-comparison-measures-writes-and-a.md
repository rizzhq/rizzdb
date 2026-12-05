---
id: ISS-0095
title: "The engine comparison measures writes and a mixed read and write load"
status: done
closed: 2026-12-05
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0095 — The engine comparison measures writes and a mixed read and write load

## Goal

- The [engine comparison](../experiments/engine-comparison.md) (ISS-0085) covers reads. Its load already shows a gap: 1M rows through SQL
  inserts in transactions of 5000 rows take 20–25 s in RizzDB against 1.5–6 s for the
  references' bulk loads, and the database is 255–396 MiB against 124–196 MiB.
- When closed: `scripts/bench/compare/compare.py` has a write class (single-row durable
  commits, batches, a bulk load, updates and deletes by key and by predicate) and a mixed
  class (serving reads while writes run, an analytic scan while writes run), each engine
  with the durability it would be deployed with, stated in the report; the results and the
  gaps are added to the comparison document, with an issue per gap.

## Behavior

- `rizzdb-sqlbench run` executes any statement of a plan (the row of a write is its count
  of rows), takes a query's own `warmups` and `repeats`, a `check` statement run after a
  query (its rows are the compared result) and `background` statements with `pace_ms`: a
  second connection runs them in order, one every `pace_ms`, while the query repeats; the
  result line states how many ran and for how long.
- `compare.py` has the classes `write` (a row inserted, updated and deleted by key with a
  commit each; statements of 1000 and 5000 rows; an UPDATE and a DELETE of 1 % of the rows
  by a predicate; the bulk load of the three tables) and `mixed` (a point read and an
  indexed range while rows are inserted, a point read while rows are updated, a grouping
  and a sum while rows are inserted and updated). Each runs on a copy of the built
  database. The report adds the mixed reads' 99th percentile and the writes done a
  second, and states each engine's durability.
- The Cloud Run job keeps its read classes (`JOB_CLASSES`): its file system is memory.

## Tests

- `rizzdb-bench`: `a_plan_writes_checks_and_reads_beside_background_writes`.
- `scripts/tests/compare_test.py`: the writing classes on every engine installed (rows
  agree, each class on its own copy), the statements' forms for each engine, a query's own
  repeats, check and background, the mixed report.

## Outcome

- Delivered as specified, except that the single-row durable commits are not comparable on
  the development session's disk (a sync takes 0.01 or 4 ms by the file's state); ISS-0124
  measures them on the bench VM. Measured in the development session, 1M rows, one run:
  the tables and the protocol are in the
  [comparison document](../experiments/engine-comparison.md) ("Writes and a mixed load",
  gap 11).
- RizzDB leads in statements of many rows among the engines with a synced commit (1000
  rows 7 ms, DuckDB 132, SQLite 66) and in reads beside writes (a point read 0.02 ms with
  195 writes a second beside it; the column-primary scans keep their 3 to 5 ms).
- The gaps, an issue each: an UPDATE or DELETE by a predicate reads the whole table into
  memory, 2.1 to 2.9 s and 700 MiB for 1 % of the rows against 14 to 400 ms (ISS-0122, P0:
  the memory is not bounded by the statement); the bulk load, 16 to 25 s against 1.3 to
  6 s (ISS-0123); the commits on a real disk (ISS-0124).
- Gates: the pre-push checks, `scripts/check-scripts.py` (shellcheck not run),
  `scripts/tests/compare_test.py`. No engine code changed: the full checks were not run
  again after ISS-0120's.
