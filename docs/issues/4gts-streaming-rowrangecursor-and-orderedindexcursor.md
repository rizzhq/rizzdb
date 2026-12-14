---
id: ISS-4gts
title: "Streaming RowRangeCursor and OrderedIndexCursor on Txn with budget and cancel inside next_batch"
status: planned
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
---

# ISS-4gts — Streaming RowRangeCursor and OrderedIndexCursor on Txn with budget and cancel inside next_batch

## Goal

In every one of the six `MS-0029` blind audit rounds, 2-5 P0s came from the same family: an OOM
that bypasses `QueryMemoryPool` or an uncancellable CPU loop that ignores
`check_query_cancel()` (FTS snapshot exec, JSON bitmap eval, facet fetch, `sort_rows.rs`,
`join/lookup.rs`, `fts_pushdown.rs`, `ordered.rs`, and now `ISS-0wfc`). The cause is the shape
of the `Txn` read API: `scan_range`, `scan_range_columns`, `scan_range_batch`,
`scan_range_keep_columns`, `index_range`, `index_range_keep_columns`, `index_read`, and
`multi_get` materialize a whole range into one `Vec`/`Batch` without a cursor or an execution
context, so every caller in `rizzdb-query` must chunk, meter, and cancel-check by hand.

When this issue closes:

- `Txn` exposes pull-based `RowRangeCursor` and `OrderedIndexCursor` (and a chunked
  `multi_get`/`fetch_rows` equivalent) that return bounded chunks (at most the engine batch
  size, e.g. 2,048 rows, and a byte cap), charge the query memory pool, and call
  `check_query_cancel()` inside `next_batch()` — bounded and cancellable by construction, building
  on the existing `chunked::KeyCursor` (cf. `refs/duckdb/src/storage/table/scan_state.cpp`,
  `refs/rocksdb/include/rocksdb/iterator.h`).
- `exec.rs` `Scan::RowRange`, `Scan::OrderedIndex`, and `Scan::OrderedIndexIn`, plus the PK/ordered
  fast paths, facets, FTS/JSON pushdown hydration, and lookup joins pull from these cursors.
- The monolithic APIs are removed or made `pub(crate)` to `rizzdb-txn`; any remaining callers
  outside `rizzdb-txn` are listed with a reason.
- Same-host benchmarks (`oltp-embedded` range scans, `rizzdb-sqlbench` `sql_pk_range_100`) stay
  within the milestone's noise bound.
