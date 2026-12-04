---
id: ISS-0092
title: "COUNT, SUM and AVG take DISTINCT"
status: in-progress
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0092 — COUNT, SUM and AVG take DISTINCT

## Goal

- `COUNT(DISTINCT x)` is a parse error (the aggregates are COUNT, SUM, AVG, MIN, MAX of a
  column); the references answer the [engine comparison](../experiments/engine-comparison.md)'s query in 1.7–10 ms.
- References: DuckDB (`refs/duckdb/src/execution/operator/aggregate/distinct_aggregate_data.cpp`),
  ClickHouse's `uniqExact` (`refs/clickhouse/src/AggregateFunctions/AggregateFunctionUniq.h`).
- When closed: COUNT, SUM and AVG accept `DISTINCT`, with a set per group (dense for a small
  integer span or dictionary codes, a hash set otherwise) charged to the query's memory;
  differential tests against SQLite, with nulls and with GROUP BY.

## Behavior

- `COUNT(DISTINCT x)`, `SUM(DISTINCT x)` and `AVG(DISTINCT x)` aggregate each group's
  distinct non-NULL values of the column `x` (SQL: NULLs are not values; values are equal
  as in `GROUP BY`, so `-0.0` and `0.0` are one value and every NaN is one). `MIN` and
  `MAX` accept `DISTINCT` with no effect. `COUNT(DISTINCT *)` is an error. The form is
  accepted wherever an aggregate is: the select list, `HAVING`, expressions over
  aggregates, and the query builder (`Agg::distinct()`); the output name is
  `count(distinct x)`.
- The executor keeps, per such aggregate, the set of (group, value) pairs it has seen and
  folds only a pair's first row. The set is typed: integers and dictionary codes without
  a value per row, other types by value. Its memory is charged to the query's budget, so
  a statement over many distinct values fails with the budget error rather than growing
  without bound.
- Statements without `DISTINCT` run as before (the same kernels).
- Not in this issue: `DISTINCT` in a facet or window aggregate, an approximate count, an
  answer from an index's or a dictionary's entry count.

## Tests

- SQLite differential: `COUNT`, `SUM` and `AVG` with `DISTINCT` over integer, float and
  text columns with NULLs, with and without `GROUP BY`, together with plain aggregates of
  the same column, on every storage.
- The aggregator on random batches (Dict, Text, integers, floats with NaN and both
  zeros, NULLs; groups split over batches) equals a set per group built from the values.
- A statement whose set exceeds the memory budget fails with the budget error.
- `HAVING COUNT(DISTINCT x) > n` and an expression over a distinct aggregate.
- The comparison's `COUNT(DISTINCT)` statement against DuckDB, in the session.
