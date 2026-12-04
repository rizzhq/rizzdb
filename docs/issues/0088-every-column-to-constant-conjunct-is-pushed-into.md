---
id: ISS-0088
title: "Every column-to-constant conjunct is pushed into a columnar scan and not evaluated again"
status: planned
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
