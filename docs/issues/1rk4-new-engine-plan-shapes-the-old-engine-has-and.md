---
id: ISS-1rk4
title: "New engine: plan shapes the old engine has and the new one lacks"
status: done
priority: P1
milestone: MS-0038
depends: []
split-from: ISS-zsh6
created: 2026-12-16
adrs: [ADR-0086]
closed: 2026-12-16
---

# ISS-1rk4 — New engine: plan shapes the old engine has and the new one lacks

## Goal

With the new engine's `EXPLAIN` (ISS-k3cj), 15 push-suite tests still fail under
`RIZZDB_ENGINE=new`. Each asserts a plan shape the old engine has and the new one does not
(the rows agree: the differential finds no difference). Deleting the old engine (ISS-zsh6)
would lose them, so each is ported, or kept out by a recorded decision with its test restated:

0. **A table not yet flushed looks empty.** `Txn::table_rows_estimate` counts the row tree's
   runs only, so a table whose rows are all in memtables estimates 0 rows, every read costs 0,
   and the full scan wins the tie: `ORDER BY price DESC LIMIT 5` over 2,000 unflushed rows
   scans instead of reading `idx_price` with `keep=last(5)`
   (`ordered_index::descending_ordered_index_limit_and_unfiltered_pushdown`). Counting the
   memtables' row versions for the new engine fixes it, but changes plans the old-vs-new
   differential then runs in its shadow inside the measured statement's memory pool and index
   counters (`ordered_index::ordered_index_early_stop_filter_limit` counts the shadow's index
   entries; `pk_pushdown::range_scans_stream_within_the_query_pool` exceeds its pool): the
   shadow must stop charging them, or the change waits for item 3.
1. **MIN/MAX from index ends.** `SELECT MIN(id), MAX(a) FROM t` reads the primary key's and
   an ordered index's ends (`IndexExtremes`); the new engine scans the table.
   (`aggregates::min_and_max_from_pk_and_ordered_index_ends`)
2. **Filters into derived tables and `WITH` items.** `SELECT * FROM (SELECT id, v FROM f
   WHERE …) d WHERE d.id = 7` reads `f` by key; the new engine reads the derived table whole
   and filters it. (`expressions_cte::a_select_over_one_cte_or_derived_table_equals_the_rows_by_hand`)
3. **An ordered read with a residual filter that stops at the limit.** `WHERE cat = 2 AND
   price BETWEEN … ORDER BY rating DESC LIMIT 5` walks `idx_cat_rating` in order, filters, and
   stops after 5 rows; the new engine keeps a rule only when the read answers every conjunct,
   so it reads every match and sorts. The same with a primary key's order and with an exact
   bitmap prefilter (`rows_fetched` 12, the new engine 1,000).
   (`ordered_index::ordered_index_early_stop_filter_limit`,
   `ordered_index::leading_in_list_on_ordered_index_sql_and_cost_rule` q3,
   `pk_pushdown::filtered_pk_equality_prefix_and_deep_limit_order_pushdown`,
   `pk_pushdown::filter_limit_prunes_exact_prefilter_projects_columns_and_counts_rows_fetched`)
4. **An `OR` of keyset bounds as index ranges.** `WHERE stock < 0 OR (stock = 0 AND id < 15)
   ORDER BY stock DESC, id DESC LIMIT 5` seeks below `(0, 15)`; the new engine scans.
   (`ordered_index::composite_keyset_or_bounds_on_ordered_indexes_and_primary_keys`)
5. **A JSON-path bitmap intersected with a scalar bitmap.** The new engine picks the scalar
   bitmap alone. (`json_facets::json_and_scalar_bitmap_intersection_and_chunked_limit`)
6. **Column-scan pushdowns.** `LIKE` and shredded JSON subcolumn filters and projections
   (zone pruning) run inside the old column scan; the new engine filters the scan's rows.
   (`expressions_cte::like_pushdown_matches_row_scan_with_overlay_and_nulls`,
   `json_facets::json_shredded_subcolumn_pushdown_zone_pruning_and_overlay`)
7. **JSON ordered top-N** (`JsonOrderedTopNScan`).
   (`json_facets::sql_ordered_index_plus_json_bitmap_top_n_parity`)
8. **Tests the cost model answers differently.** On tables of 3–5 rows the new engine scans
   where the old one's rules took an index (`ordered_index::order_by_nulls_first_last_and_index_pushdown`,
   `json_facets::json_path_operators_typed_extractors_cast_and_expr_group_by`);
   `fts::final_blind_audit_p0_regressions` expects a join to exceed a memory pool, which the
   new engine does not reach because it filters the joined table before building it.

When the issue closes, every item is ported or decided (a decision in `## Outcome`, an ADR
where it changes a documented contract), and the push suite passes with `RIZZDB_ENGINE=new`.

## Tests

- Each test above passes with `RIZZDB_ENGINE=new`, unchanged for a ported item and restated
  for a decided one, and still passes on the old engine until ISS-zsh6.
- A unit test in `rizzdb-exec` for each ported shape (the read it asks of storage).
- The bench gate of ISS-zsh6 runs after this issue.

## Outcome

Every item is ported; four tests are restated where they asserted the old engine's operator
names or a choice the cost model makes differently on a few rows. The push suite passes with
`RIZZDB_ENGINE=new` (1,667 of 1,668; the one failure is the differential's own routing test,
which asserts that both engines run) and in default mode with the differential on (1,668).

- **0. Unflushed tables (ported).** `Storage::table_rows_estimate` counts the memtables' row
  versions as well as the row tree's runs. The differential's shadow now runs under
  `ExecCtx::unmetered()`, which keeps the statement's cancel token and charges no pool, and
  inside `ordered_entries_unrecorded` and `profile::unrecorded`, so it no longer moves the
  measured statement's counters or memory.
- **1. MIN/MAX from key ends (ported).** `IndexExtremes`: the primary key's and an ordered
  index's first or last entry (`Storage::pk_extreme`, `index_extreme`).
- **2. Filters into derived tables (ported).** A derived table that only renames and filters one
  table merges into its statement, the inner filter first, so the outer key reaches the read.
- **3. Ordered reads that run the filter and stop (ported).** `Read::Stop` walks the primary key
  or an ordered index in the sort's order, runs the filter per row and stops after `n` kept
  rows and their ties (`Storage::ordered_filter_limit`), optionally only over a bitmap scan's
  rows (`exact` when they pass the whole filter).
- **4. Keyset `OR` bounds (ported).** `a > x OR (a = x AND b > y)` in any branch order and
  nesting, mixed directions included, reads one side of the key's tuple.
- **5. JSON bitmap ∩ scalar bitmap (ported).** The JSON-path bitmap's rows are intersected with
  the rows the bitmap indexes of the equalities keep (`Storage::bitmap_rows`).
- **6. Column-scan pushdowns (ported).** `LIKE` tests, scalar JSON-path tests (`json_filters`)
  and JSON-path reads (`json_projs`, computed after the table's columns) go into the table
  scan, so shredded subcolumns answer them without the documents; other reads compute the
  paths from the JSON column.
- **7. JSON ordered top-N (ported).** A read in order takes only the JSON bitmap's rows
  (`txn::Prefilter::Rows`), printed `prefilter=JsonBitmap … candidates=n`.
- **8. Cost-model differences (decided).** `order_by_nulls_first_last_and_index_pushdown`
  inserts 2,000 more rows, so reading two index entries is cheaper than the scan;
  `json_path_operators_…` accepts the scan with the JSON test pushed down on its five rows;
  `fts::final_blind_audit_p0_regressions` passes unchanged once read batches charge the query
  pool while handed out.
- **Restated:** `json_and_scalar_bitmap_intersection_and_chunked_limit` and
  `sql_ordered_index_plus_json_bitmap_top_n_parity` accept `Empty <table>`, `stop=first(0)` and
  the ordered read over the JSON bitmap as well as the old names; the shredded-subcolumn test
  accepts the filter's path among `json_projs`. ADR-0086 is amended with the new plan text.

Unit tests in `rizzdb-exec` cover each ported read (the storage calls it makes). The bench
gate runs in ISS-zsh6. The issue adds about 2,000 lines to `rizzdb-exec`, so ISS-zsh6's
deletion must remove more to meet the milestone's line budget.
