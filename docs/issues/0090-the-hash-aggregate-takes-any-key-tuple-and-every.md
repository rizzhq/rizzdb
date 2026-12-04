---
id: ISS-0090
title: "The hash aggregate takes any key tuple and every aggregate over every numeric type"
status: planned
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0090 — The hash aggregate takes any key tuple and every aggregate over every numeric type

## Goal

- The aggregate's typed kernel covers no key or one integer key with COUNT, SUM and AVG of
  integers. Anything else (a second key, a text key, a float argument, MIN or MAX) goes
  through `BTreeMap<Vec<Value>, u32>` (`rizzdb-query/src/exec.rs`) with a key vector
  allocated per row. In the [engine comparison](../experiments/engine-comparison.md) (column-primary, 1M rows): GROUP BY two keys 249 ms
  against DuckDB's 13 and ClickHouse's 64.
- The class: every grouped aggregate outside the one-integer-key case.
- References: DuckDB's `GroupedAggregateHashTable`
  (`refs/duckdb/src/execution/aggregate_hashtable.cpp`) and perfect-hash aggregate;
  ClickHouse's hash table per key shape
  (`refs/clickhouse/src/Interpreters/AggregatedDataVariants.h`).
- When closed: fixed-width key tuples (integers, booleans, floats, dictionary codes once
  ISS-0087 gives them) are packed into one hash key, other keys are serialised; every
  aggregate function over every numeric type runs in the typed kernel; groups are ordered
  only when the statement asks. Differential tests against the present path. With ISS-0084
  (many groups) and ISS-0050 (top-N over groups).
