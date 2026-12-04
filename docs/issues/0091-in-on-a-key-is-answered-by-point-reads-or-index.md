---
id: ISS-0091
title: "IN on a key is answered by point reads or index seeks"
status: in-progress
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0091 — IN on a key is answered by point reads or index seeks

## Goal

- `x IN (a, b, c)` is parsed into `x = a OR x = b OR x = c`, and the planner has a point
  read only for one `pk = literal`: ten rows by a list of primary keys take 20.8 ms on a
  column-primary table and 2254 ms on a row-primary one (a full scan), against 0.06 ms
  (SQLite), 0.98 (DuckDB) and 5.0 (ClickHouse) in the [engine comparison](../experiments/engine-comparison.md).
- The class: "the rows with these ids" (a page of results, an ORM's eager load) and
  `status IN (...)` filters, in every application.
- References: SQLite seeks the index per list value (`refs/sqlite/src/wherecode.c`,
  `codeINTerm`); ClickHouse's key condition on a set
  (`refs/clickhouse/src/Storages/MergeTree/KeyCondition.cpp`); DuckDB pushes the list into
  the scan (`refs/duckdb/src/optimizer/filter_combiner.cpp`, `TryPushdownInFilter`).
- When closed: `IN` over literals and parameters stays one node; on the primary key it is
  one batched point read (`get_many_by_pk_projected`), on the leading column of an ordered
  index a seek per value, elsewhere a set predicate pushed into the scan; `NOT IN` and nulls
  keep SQL's semantics. Tests: differentials against SQLite with duplicates, nulls, empty
  and long lists; the plan shows the access path.
