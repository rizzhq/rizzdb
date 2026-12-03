# Phase 68 — Demo Latencies from the Query Profile (`#40`)

- **Status:** Closed (2026-12-03; fast tier, local checks only; the full phase-close checks were still running at this commit)
- **Roadmap item:** `#40`
- **Goal:** Cloud Trace of the demo (2026-12-02) showed a sorted search page at 4.4 s in a
  burst, the first full-text queries of an instance at 0.5–1 s, a facet request with a wide
  price range at ~180 ms and the analytics queries at 0.14–2 s. The Phase 67 profile says where
  each spends its time on the 1M-product database; this phase removes the largest of those
  costs.

## Behavior

- **`facet_rows` pages from the row set.** When the engine request is the whole query (no
  residual filter), the rows it matches come as a set without a row read
  (`Txn::try_facet_matched_rows`, [ADR 0032 amendment](../adr/0032-filtered-facet-counts-and-bitmap-selection.md#2026-12-02-phase-68-the-matched-rows-as-a-set-a-wide-range-from-the-column));
  the total is its size. The page is then, in this order of preference:
  - *by relevance* (a full-text query without a sort): BM25 within the set;
  - *by one column with a bitmap index and no condition in the query*: the column's counts
    under the request say which values the page spans (at most 64), and each such value's rows
    are its matched rows in `RowId` order: bitmaps only;
  - *by the leading columns of an ordered index* (one direction, not nullable, not `Float64`):
    the index walked in order, keeping the entries whose row is in the set, until the page and
    its ties are full (`Txn::index_entries_within`; no row read). Only when the set is dense
    enough (`16 × page × rows / |set| ≤ |set|`), and abandoned after `|set| / 8` entries (at
    least 4,096) for the next way: the rows kept may all lie late in the order;
  - *otherwise*: the sort columns of the set's rows (not the filter's columns), the page chosen
    by selection, integer columns compared in place.

  The order is unchanged (the keys, then `RowId`), as is the result of a query with a residual,
  of a transaction with writes on the table, and when an index does not cover the snapshot
  (the candidates are read as before). Before, every matching row was read with the filter's
  and the sort's columns and pushed through a heap.
- **A full-text match as a set** (`Candidates::from_u32`): each 64k chunk built at once from its
  ascending ids instead of a map lookup and a push per id.
- **A wide range of a column table from the column.** A facet range conjunct (Phase 66) whose
  entries to read are more than an eighth of the table's rows is read by one filtered scan of
  the column, not from the ordered index (an entry and its row's visibility cost about ten
  times a scanned value).
- **An ordered page under a filter reads rows in two steps** (`Txn::index_range_filter_limit`
  with the predicate's columns): a chunk's rows are first read with those columns only, and
  whole rows only for the entries that pass, up to the limit and its ties. Before, a chunk of
  384 whole rows of a column table was read to keep 24.
- **Aggregation by one integer key of any span.** Rows whose key lies beyond the typed
  kernel's 65,536-value window fold into typed sparse groups (a hash map from key to slot,
  `i128` sums) instead of the per-row `Value` fold; when every row was typed, the groups are
  built from the totals in key order without the `Vec<Value>` key index. An aggregate's
  `ORDER BY … LIMIT` selects its first groups (ties in key order) instead of sorting all.

## Tests

- `facade_and_server::facet_rows_pages_from_the_row_set_equal_the_sorted_rows` and
  `…_of_a_column_table_…`: 6,000 rows inserted in a scrambled id order, seven query shapes
  (selections, a match, a range, a match alone, a condition on the sort column, a residual),
  three sort columns (an ordered index, a bitmap index, none) in both directions, seven pages
  each, and the page without a sort, against the model's rows sorted by the key and insertion
  order; again after updates, deletes and inserts. A page from the set reads exactly its own
  rows (`rows_fetched`). The same test checks an ordered SQL page under a filter (the two-step
  read), by a unique order and by price alone (the limit's ties).
  Mutation-checked: seven faults in the new reads (the value offset, the walk's ties, the
  recheck, the dirty rows, the selection, the two-step read's ties and its predicate) each
  fail it.
- `exec::kernel_tests::keys_beyond_the_span_fold_typed`,
  `a_limited_order_selects_the_same_groups_as_the_sort`; the existing
  `typed_kernel_equals_value_fold` (keys of any span against the per-row fold) now runs the
  sparse groups.
- `facet_paths::wide_ranges::{lsm,column}` (Phase 66) cover the range read from the column.

## Outcome

- Delivered as specified. Medians of seven warm requests on the 1M-product demo database, the
  Phase 67 binary against this one, same local container (indicative; Cloud Trace of the
  deployed demo was not read again):

  | Request (the operation named) | Before | After |
  | --- | --- | --- |
  | `q=headphones&sort=price`: `FACET ROWS` (170k matches) | 36.6 ms | 5.7 ms |
  | the same request, all engine operations | 45 ms | 9.5 ms |
  | `q=headphones&sort=-rating`, all operations | 44 ms | 11 ms |
  | `q=headphones&sort=id`, all operations | 44 ms | 19 ms |
  | `q=headphones&sort=-price&page=3`, all operations (walk abandoned) | 45 ms | 27 ms |
  | `q=wireless`: `FACET ROWS … ORDER BY BM25` | 4.9 ms | 2.8 ms |
  | `category=2&min_price=10000&max_price=90000`, all operations | 265–275 ms | 44 ms |
  | the same sorted by rating: `FACETS` | 138 ms | 50 ms |
  | `category=2&min_price=10000&max_price=12000`: the ordered SQL page | 34 ms | 2.8 ms |
  | analytics "top 10 products" (CTE aggregate + join) | 238 ms | 113 ms |
  | analytics, all operations | 375–385 ms | 254–274 ms |

  The Phase 67 outcome's first readings (117 ms for the sorted page, 30 ms for BM25) were taken
  on a loaded machine; the table's "before" is the same code measured quietly.
- **Not done** (`#42` unless noted):
  - The facet counts of a narrow range (`min_price=10000&max_price=12000`, 2,391 rows) still take
    32 ms; not profiled further in this phase.
  - "Revenue by category" (102 ms) and "orders by status" (41 ms) are unchanged: their time is
    the streamed scan of a row table, which bypasses the block cache.
  - A sorted page of a set that lies late in the order abandons the index walk and sorts the
    set's sort column (27 ms above).
  - The CTE aggregate still builds every group's output row before ten are kept.
  - The cold costs seen in Cloud Trace (the first full-text queries of an instance, 0.5–1 s; a
    4.4 s page in a burst) were not reproduced locally; whether the warm-path changes move
    them is to be read from the deployed demo's traces.
