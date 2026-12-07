---
id: ISS-0097
title: "A list of values on the leading column of an ordered index is a seek per value"
status: done
priority: P2
milestone: MS-0014
depends: []
split-from: ISS-0091
created: 2026-12-04
closed: 2026-12-07
---

# ISS-0097 — A list of values on the leading column of an ordered index is a seek per value

## Goal

- A list of values on the leading column of an ordered index (`WHERE dim_id IN (3, 7, 9)
  ORDER BY ... LIMIT`) is not an index read: the planner takes an equality prefix of one
  value only, so the statement scans the table (ISS-0091 made the primary-key case point
  lookups; a bitmap-indexed column already takes a bitmap scan).
- Reference: SQLite seeks the index once per list value (`refs/sqlite/src/wherecode.c`,
  `codeINTerm`).
- When closed: such a list reads the index range of each value (in order of the values, so
  an `ORDER BY` on the index's columns can still stop early when the statement's order
  allows a merge), the conjunct leaves the residual, and the cost rule that weighs an
  unbounded ordered read against a scan applies to the sum of the ranges. Tests against the
  reference evaluator on every storage.

## Outcome

- Added `Scan::OrderedIndexIn` in `crates/rizzdb-query/src/plan.rs`: when an ordered index's leading column has a multi-value `IN` list or `OR` of equalities (`leading_in_values`, non-`Float64` key types), `ordered_scan` builds one `KeyRange` per distinct value (including optional equality tail `eq_tail` and range bounds on the next column), supports both per-range `ORDER BY … LIMIT` pushdown (`keep_of_in`) and cross-range early stopping (`stop_across_ranges` when `ORDER BY` starts with the leading column), strips the answered `IN` list, `eq_tail`, and range conjuncts from `residual`, and formats `OrderedIndexIn` in `EXPLAIN`.
- Extended `ordered_estimate` and `unbounded_ordered_or_cheaper` so unbounded `OrderedIndexIn` scans sum `ordered_range_estimate` across all ranges (or use `prefix_bitmap_estimate_in` when a bitmap index exists) and weigh the total against bitmap and full-scan alternatives.
- Implemented execution in `crates/rizzdb-query/src/exec.rs`: iterates each range with `index_range_keep_columns` (stopping early when `stop_across_ranges` reaches `limit`) or `index_range_filter_limit` (when a residual filter matches `ORDER BY … LIMIT`), merges batches into `RowId` order, and updates `Trace::rows_fetched`.
- Verified with 720 randomized queries across `RowStorage::Lsm`, `RowStorage::Column`, and `RowStorage::Reference` (`ordered_planner::leading_in_list_equals_the_row_store_on_every_storage`) plus SQL and cost-model crossover tests (`sql::leading_in_list_on_ordered_index_sql_and_cost_rule`).
- Measured over pgwire TCP (`psycopg`, release `rizzdb-server`, 200k rows, 500 distinct `dim_id` values):
  - `WHERE dim_id IN (3, 7, 9) ORDER BY ts DESC LIMIT 20`: **10.20 → 0.86 ms** (col, **11.8×**), **20.26 → 0.88 ms** (row, **23.0×**).
  - `WHERE dim_id IN (3, 7, 9) ORDER BY dim_id DESC, ts DESC LIMIT 20`: **0.39 ms** (col, **26.4×**), **0.44 ms** (row, **45.8×**).
  - `WHERE dim_id IN (3, 7, 9) AND amount > 50000 ORDER BY ts DESC LIMIT 20`: **1.17 ms** (col), **1.36 ms** (row).
  - Unbounded `SELECT COUNT(*), SUM(amount) WHERE dim_id IN (3, 7, 9)`: **9.04 → 1.83 ms** (col, **4.95×**), **19.57 → 3.17 ms** (row, **6.18×**).

