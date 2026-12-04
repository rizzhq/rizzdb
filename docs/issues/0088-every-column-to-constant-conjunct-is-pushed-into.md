---
id: ISS-0088
title: "Every column-to-constant conjunct is pushed into a columnar scan and not evaluated again"
status: in-progress
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0088 — Every column-to-constant conjunct is pushed into a columnar scan and not evaluated again

## Goal

- `pushdown_of` (`rizzdb-query/src/plan.rs`) pushes the conjuncts of the first usable column
  only, and the whole `WHERE` is evaluated again on each batch. In the [engine comparison](../experiments/engine-comparison.md) (column-primary,
  1M rows): two predicates 40 ms against DuckDB's 3.4 and ClickHouse's 9.8; a filter passing
  50 % of the rows 20 ms against 3.1.
- The class: every columnar scan with more than one predicate, or with a predicate that
  passes many rows.
- References: DuckDB narrows a selection vector filter by filter
  (`refs/duckdb/src/storage/table/column_segment.cpp`, `row_group.cpp`); ClickHouse's
  `PREWHERE` (`refs/clickhouse/src/Storages/MergeTree/MergeTreeRangeReader.cpp`).
- When closed: every conjunct comparing a column with a constant is pushed; the scan
  evaluates them column by column with a shrinking selection (zone maps first), reads the
  remaining columns for the selected rows only, and the residual no longer holds what the
  scan decided. Differential tests over random conjunctions of every type and null pattern.

## Behavior

Found at the start (2026-12-04, the comparison's 1M rows, column-primary, the session, ms):
`COUNT(*) WHERE flag = true` 35, `WHERE qty >= 15` 10, `WHERE flag = true AND qty >= 15` 35,
the same with the conjuncts in the other order 23. So three costs: a pushed predicate on a
column that is neither an integer nor a dictionary is tested value by value through `Value`
(Bool: 35 ms against 10 for an integer); the conjuncts after the first column's are
evaluated by the executor on every row the scan returns; and the executor evaluates the
pushed conjuncts again.

- **A scan takes a conjunction of ranges.** The filter of the columnar read
  (`TableReader::scan`, `Txn::table_columns`, the query's `Reader::table_columns`, the LSM
  columnar scan and its oracle) is a list of `ValueRange`, at most one per column: a row is
  kept when every range holds (NULL never passes any). An empty list is no filter. The
  filter columns are read even if not projected.
- **Evaluation in the LSM scan.** A group is skipped when the zone of any range's column
  excludes it (or a constant slot fails its range). Inside a slice the ranges are tested in
  the order given, each over the rows the previous ones kept: decoded over the slice's put
  range when at least an eighth of it is still kept, gathered at the kept rows otherwise
  (the rule of late materialization, unchanged); a filter column that is also an output
  takes its kept values from that test. The output columns are read for the kept rows only,
  as before. Merge winners and memtable rows are tested against every range.
- **Typed tests.** A range on Bool and Float64 columns is tested on the column's values
  without building a `Value` per row (integers and dictionary codes already are).
- **The planner** pushes one range per column for every column with a usable conjunct
  (`column op literal`, `op` not `<>`, a literal of the column's type; not Json), in the
  order of the columns' first conjuncts, each folded from all of that column's conjuncts. A
  column whose conjuncts contradict each other pushes its first conjunct's range, as before
  (an empty range has no form), and its conjuncts stay in the residual.
- **The residual** no longer holds the conjuncts the pushed ranges decide; a statement
  whose whole `WHERE` is pushed evaluates no filter in the executor and reads the filter
  columns only inside the scan.
- **`EXPLAIN`** lists every pushed range.
- **Results do not change.** Not in this issue: the order of the tests by selectivity
  (the statement's order is kept), `OR`, `IN` lists, `<>` and `LIKE` in the scan, a
  predicate tested on encoded values other than integers and dictionary codes (ISS-0094).

## Tests

- `rizzdb-lsm` / `rizzdb-txn`: the scan against the reference and the merge oracle over
  random histories with two and three ranges (key, text, a contradictory pair, a range no
  row passes), every batch size; exact counters for a second filter on the dense and the
  sparse side of the rule; a filter column that is an output and one that is not; a group
  skipped by the second range's zone; merge winners and memtable rows failing the second
  range; NULLs in each filter column.
- `rizzdb-query`: the planner pushes one range per column and the residual drops them
  (`EXPLAIN` text; a `<>`, an `OR`, a Json conjunct and a contradictory pair stay
  residual); the differentials over random conjunctions on every column type with NULLs
  (Float64 with NaN and −0.0) against the row path; the write-set overlay with two ranges.
- The comparison's filter statements before and after, in the session.
