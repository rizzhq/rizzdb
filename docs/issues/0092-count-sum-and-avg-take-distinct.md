---
id: ISS-0092
title: "COUNT, SUM and AVG take DISTINCT"
status: planned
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
