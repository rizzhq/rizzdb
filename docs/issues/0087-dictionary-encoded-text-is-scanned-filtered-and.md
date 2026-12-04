---
id: ISS-0087
title: "Dictionary-encoded text is scanned, filtered and grouped by code"
status: planned
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0087 — Dictionary-encoded text is scanned, filtered and grouped by code

## Goal

- The storage encodes low-cardinality text as a dictionary (`rizzdb-lsm/src/encoding.rs`),
  but a scan materialises one `Arc<str>` per row, a filter compares strings per row and
  GROUP BY hashes and orders strings. In the [engine comparison](../experiments/engine-comparison.md) (column-primary, 1M rows): text equality
  155 ms against DuckDB's 7.9; GROUP BY a text of 5 values 152 ms against 7.1; of 1000 values
  290 ms against 8.2. The same GROUP BY on an integer of 10 values takes 10.5 ms.
- The class: filters and groupings on status, category, country and other text of few
  distinct values, in every schema.
- References: DuckDB's dictionary vectors (`refs/duckdb/src/storage/compression/dict_fsst.cpp`,
  `planner/table_filter_state.cpp` `TryFilterDictionary`,
  `execution/aggregate_hashtable.cpp` `TryAddDictionaryGroups`); ClickHouse's
  `LowCardinality` (`refs/clickhouse/src/Columns/ColumnLowCardinality.*`,
  `Interpreters/AggregationMethod.h`).
- When closed: a scan of a DICT chunk returns codes with the chunk's dictionary
  (`ColumnVec::Dict`); a pushed text predicate is evaluated once per dictionary entry and
  applied to the codes, a chunk without a matching entry is skipped; the aggregate maps a
  chunk's dictionary entries to groups once and adds by code; text is materialised for
  returned rows only. Differential tests against the present path on PLAIN and DICT chunks,
  nulls, and dictionaries that differ between chunks.
