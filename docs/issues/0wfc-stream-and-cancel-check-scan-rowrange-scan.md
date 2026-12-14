---
id: ISS-0wfc
title: "Stream and cancel-check Scan::RowRange, Scan::OrderedIndex, and ordered tie-group walks"
status: done
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-14
adrs: [ADR-0064]
closed: 2026-12-14
---

# ISS-0wfc — Stream and cancel-check Scan::RowRange, Scan::OrderedIndex, and ordered tie-group walks

## Goal

Address two pre-existing P0 resource/cancellation bounds defects surfaced by the `MS-0029` closing blind audit on `55fd618`:

1. **Cooperative cancellation in primary-key scan loops (`crates/rizzdb-txn/src/txn/read.rs`)**: Poll `rizzdb_core::check_query_cancel()?` per chunk in `scan_range_filter_limit_columns`, `scan_range_filter_limit`, `key_read_unguarded`, `key_keep_read_unguarded`, `scan_range_columns`/`scan_range_batch`, `scan_range_unguarded`, and `pk_extreme` so `CancelToken` and statement timeouts interrupt large PK range scans and PK `ORDER BY ... LIMIT` filter pushdowns.
2. **Bounded streaming & tie-group metering (`crates/rizzdb-query/src/exec.rs`, `crates/rizzdb-txn/src/ordered.rs`, `crates/rizzdb-query/src/facets/sort_rows.rs`, `crates/rizzdb-query/src/sql/json_pushdown.rs`)**:
   - Stream `Scan::RowRange` and `Scan::OrderedIndex` / `Scan::OrderedIndexIn` in chunks with `QueryMemoryPool` accounting instead of materializing an entire range before `ctx.charge_batch(batch)`.
   - Bound tie-group tuple collection inside `Txn::index_entries_within_range` (falling back cleanly via `Ok(None)` when tie-group memory exceeds a bounded threshold) and meter returned entries in `facets/sort_rows.rs::walk_sorted`.

## Behavior

- `rizzdb_core::ReadBudget` (`rizzdb_core::query_memory`): a lower layer holds one while it fills
  a buffer for the running query. `grow(bytes)` polls `check_query_cancel()` and charges the
  query's `QueryMemoryPool` (`MemoryBudgetExceeded` past the limit); `try_grow(bytes, cap)`
  charges only if the pool has room and the budget stays within `cap` (`Ok(false)` otherwise);
  drop refunds. `rizzdb-query` installs the pool bridge (`QueryMemoryHooks`) when a pool or
  `ExecCtx` is created; outside a metered query the hooks do nothing.
- `rizzdb-txn` PK reads (`scan_range`, `scan_range_columns`/`scan_range_batch`,
  `scan_range_chunks`, `scan_chunks`, `scan_range_filter_limit(_columns)`, `key_read`,
  key keep/tie loops, `pk_extreme`), ordered-index reads (`index_read`, `index_read_rev`,
  `index_read_row_ids`, keep/tie loops behind `index_range_keep(_columns)`), and the projected
  row fetch `fetch_from_store` (now one `multi_get` per work batch) poll cancellation per chunk
  and charge the entries, rows, or columns they keep; the charge returns when the call returns.
- `Txn::index_entries_within_range` charges its kept entries with `try_grow` and returns
  `Ok(None)` (the caller's fallback plan) when the tie group outgrows the pool or 64 MiB.
- `facets/sort_rows.rs::walk_sorted` charges the entries it returns (held while their rows are
  read); `Scan::OrderedIndexIn` charges the per-range batches it gathers before the combined
  batch is charged whole.
- Unchanged: results, orders, and the plans chosen; `Scan::RowRange`/`Scan::OrderedIndex` still
  return one batch in `RowId` order (float aggregates depend on it) — streaming cursors are
  `ISS-4gts`.

## Tests

- `rizzdb-txn` `read_bounds::whole_range_reads_poll_cancellation_between_chunks`: on reference,
  LSM and column-primary storage, every whole-range read (`scan_range`, `scan_range_columns`,
  `index_range_keep_columns(All)`, `index_range_keep(First, tie)`,
  `index_range_keep_columns(First, tie)`) of 3,000 rows in work batches of 64 returns
  `QueryCancelled` when the cancel hook trips after 4 polls (all returned `Ok` before).
- `read_bounds::whole_range_reads_charge_the_query_pool_and_refund_on_return`: the same reads
  charge more than 64 KiB while filling, refund to 0 on return, and with a 64 KiB cap fail with
  `MemoryBudgetExceeded`, never holding more than the cap and refunding to 0.
- `read_bounds::an_index_walk_whose_tie_group_outgrows_the_pool_falls_back`: an
  `index_entries_within` walk whose tie group is a whole category returns it unbounded and
  `None` when the pool has no room for it.
- `rizzdb-query` `sql::pk_pushdown::whole_range_scans_fail_cleanly_past_the_query_pool`: PK and
  ordered-index range `SELECT`s past a 1 MiB pool fail with `MemoryBudgetExceeded`, small ranges
  answer, and the pool is back at 0 after each.

## Outcome

Delivered as specified in `## Behavior`, with one deliberate difference from the goal's wording:
`Scan::RowRange`/`Scan::OrderedIndex` are not yet streamed to the executor, because the
executor's `RowId` order (float aggregates depend on it) needs the whole range; instead every
buffer `rizzdb-txn` fills for them is charged to the query pool while it is filled and every
chunk polls cancellation (`rizzdb_core::ReadBudget`, `ADR-0064` amendment). True streaming is
`ISS-4gts`.

- New tests fail without the `rizzdb-txn` changes (verified by stashing them): the cancel test
  saw every read return `Ok`, the pool test saw no charge.
- Gate: `scripts/check-closeout.py --pre-push` (8/8, 1,576 tests); hosted CI after push. No
  hot-path benchmark run: the added work per chunk is one cancel poll and one estimate pass
  over the chunk, and the A/B for scan paths runs with `ISS-4gts`.
