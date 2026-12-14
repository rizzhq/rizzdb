---
id: ISS-4gts
title: "Streaming RowRangeCursor and OrderedIndexCursor on Txn with budget and cancel inside next_batch"
status: done
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
adrs: [ADR-0067]
closed: 2026-12-14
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

## Behavior

- `rizzdb_txn::RowCursor` (ADR-0067): `Txn::scan_range_cursor(t, range, keep, columns)` and
  `Txn::index_ranges_cursor(i, ranges, keep, shared_limit, columns)` read a range's overlaid
  entries once (`RowId` + own image, 16 bytes each, held in the query pool) and return rows as
  batches in ascending `RowId` order: at most `stream_batch_rows` rows and about 256 KiB each,
  cancellation polled before every batch.
- `scan_range_keep_columns` / `index_range_keep_columns` collect the cursor (one code path).
- `Reader::scan_range_stream` / `Reader::index_ranges_stream` expose the cursors; the
  executor's `Scan::RowRange`, `Scan::OrderedIndex` and `Scan::OrderedIndexIn` read them as a
  stream (rows fetched counted per batch). The `ORDER BY … LIMIT` filter pushdowns keep their
  own early-stopping chunked reads.
- A range whose result fits in the pool now answers however much the scan reads (an index
  range of 2,000 rows × 400 bytes in a 1 MiB pool; a `count(*)` over 8,000 such rows).

## Tests

- `rizzdb-txn` `read_bounds::range_cursors_stream_bounded_batches_in_row_id_order` (three
  storages: bounded batches, `RowId` order across batches, same rows as the whole read, own
  update/delete overlaid, peak pool use below the whole read's, cancellation between batches).
- `rizzdb-query` `sql::pk_pushdown::range_scans_stream_within_the_query_pool` (was
  `whole_range_scans_fail_cleanly_past_the_query_pool`).

## Outcome

Done. `RowCursor` (ADR-0067) streams PK and ordered-index ranges as bounded batches in `RowId`
order. The executor's `Scan::RowRange`, `Scan::OrderedIndex` and `Scan::OrderedIndexIn` read the
cursors through `Reader::scan_range_stream` / `Reader::index_ranges_stream`.

- **Performance (same host, baseline `046e439`, alternating runs, medians):** sqlbench (50k rows,
  `(cat, price)` index): `sql_pk_range_100` −10.6 %, `sql_pk_range_5000_sum` −0.7 %,
  `sql_pk_range_5000_rows` −2.7 %, `sql_pk_in_50` −13.5 %, `sql_ix_in_rows` −15.4 %, the others
  within ±5 %. `oltp-embedded` (7 runs each): range scans 3a −3.7 %, 3b +0.1 %, point reads within
  ±6 %. That machine's run-to-run spread is ±20 %; bulk load (−13.5 %) does not touch this
  change.
- **Regression found and fixed:** the first cursor read the PK range's keys and then fetched the
  rows by id. That was 40 % slower on a 5,000-row range than the fused projected key read.
  Ranges in transactions that did not write the table now read row ids only (without keys,
  8 bytes each); the keyed read stays for own writes and `First`/`Last` keeps.
- **Remaining whole-range callers outside `rizzdb-txn`:**
  - `facets/plan.rs` `index_range_keep_columns` (bounded by the facet's `First`/`Last` keep);
  - the `VirtualReader` and `CatalogReader` forwarding and the virtual-table fallback (no store
    behind them);
  - id-list fetches (`fetch_rows_columns`) in FTS/JSON pushdown, `expr_eval/scan.rs` and
    `sort_rows`, already chunked by their callers;
  - `rizzdb-bench`.

  ISS-v17h turns this list into a lint allowlist.
- **Not done:** a cursor still holds its range's entries (row id + own image, 16 bytes each,
  charged to the pool) until it ends. A key-chunked cursor for ranges whose ids exceed the pool
  is left out: the executor needs global `RowId` order.

