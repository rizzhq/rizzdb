---
id: ISS-1rk4
title: "New engine: plan shapes the old engine has and the new one lacks"
status: in-progress
priority: P1
milestone: MS-0038
depends: []
split-from: ISS-zsh6
created: 2026-12-16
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
