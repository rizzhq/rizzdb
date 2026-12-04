---
id: ISS-0096
title: "A list of values in a filter is a set membership test, not a chain of comparisons"
status: planned
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0091
created: 2026-12-04
---

# ISS-0096 — A list of values in a filter is a set membership test, not a chain of comparisons

## Goal

- `x IN (v1, ..., vn)` (an `OR` of equalities on one column) that no key or index answers
  is evaluated per row as n comparisons: over 1M rows of a column-primary table a list of
  1025 values takes 1.3 s, 5000 values 5.9 s, 20 000 values 24 s and 200 000 values 239 s
  (the session, 2026-12-04, `SELECT COUNT(*) FROM facts WHERE id IN (...)` past the bound of
  ISS-0091's point lookups; the same for a list on a column without an index). The time
  grows with rows times values.
- The class: `IN` lists on any column (ids from another system, a set of statuses or
  categories), and primary-key lists longer than the point lookups take.
- References: DuckDB pushes the list into the scan as one filter
  (`refs/duckdb/src/optimizer/filter_combiner.cpp`, `TryPushdownInFilter`); ClickHouse builds
  a set once and probes it per row (`refs/clickhouse/src/Interpreters/Set.cpp`).
- When closed: a conjunct that is a list of values of one column is evaluated as one
  membership test per row (a sorted array or a hash set built once per statement; a bitmap
  of dictionary codes once ISS-0087 gives codes), pushed into the columnar scan with zone
  maps skipping groups outside the list's minimum and maximum; `NOT IN` likewise; SQL's
  three-valued semantics with NULL in the list kept. Then the bound of the point lookups
  (`MAX_POINT_KEYS`) is set by a measured break-even on both storages. Differential tests
  against the present evaluation.
