---
id: ISS-0wfc
title: "Stream and cancel-check Scan::RowRange, Scan::OrderedIndex, and ordered tie-group walks"
status: planned
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-14
---

# ISS-0wfc — Stream and cancel-check Scan::RowRange, Scan::OrderedIndex, and ordered tie-group walks

## Goal

Address two pre-existing P0 resource/cancellation bounds defects surfaced by the `MS-0029` closing blind audit on `55fd618`:

1. **Cooperative cancellation in primary-key scan loops (`crates/rizzdb-txn/src/txn/read.rs`)**: Poll `rizzdb_core::check_query_cancel()?` per chunk in `scan_range_filter_limit_columns`, `scan_range_filter_limit`, `key_read_unguarded`, `key_keep_read_unguarded`, `scan_range_columns`/`scan_range_batch`, `scan_range_unguarded`, and `pk_extreme` so `CancelToken` and statement timeouts interrupt large PK range scans and PK `ORDER BY ... LIMIT` filter pushdowns.
2. **Bounded streaming & tie-group metering (`crates/rizzdb-query/src/exec.rs`, `crates/rizzdb-txn/src/ordered.rs`, `crates/rizzdb-query/src/facets/sort_rows.rs`, `crates/rizzdb-query/src/sql/json_pushdown.rs`)**:
   - Stream `Scan::RowRange` and `Scan::OrderedIndex` / `Scan::OrderedIndexIn` in chunks with `QueryMemoryPool` accounting instead of materializing an entire range before `ctx.charge_batch(batch)`.
   - Bound tie-group tuple collection inside `Txn::index_entries_within_range` (falling back cleanly via `Ok(None)` when tie-group memory exceeds a bounded threshold) and meter returned entries in `facets/sort_rows.rs::walk_sorted`.
