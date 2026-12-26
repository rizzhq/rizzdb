---
id: IS-3t7y
title: "Fix txn fallback scans, undo/preimage metering, array func pre-reserve, and PreAggJoin fallback"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-3t7y — Fix txn fallback scans, undo/preimage metering, array func pre-reserve, and PreAggJoin fallback

## Goal

Close every P1 finding surfaced by the blind BARS re-audit across `txn-core` and `exec-core`:

1. **`txn-core`:**
   - Replace unbounded `scan_committed`/`scan_unguarded` (`read_all`) in `row_id_by_unique_index`,
     `assert_unique_index_exists`, `lookup_by_scan_unguarded`, and `facets_by_scan_unguarded`
     (`crates/rizzdb-txn/src/txn/read.rs`, `index/read.rs`) with streaming projected chunk scans
     enforcing `check_cancel()` and early exit without materializing the full table or blobs.
   - Charge `undo_bytes` to `write_mem_guard` and track actual `Row::heap_bytes()` for
     `delete_preimages` (replacing flat 128 B overhead), plus fix `IdSpillBuffer`/`RowSpillBuffer`
     `.tmp` cleanup on first-flush I/O error.
2. **`exec-core`:**
   - Pre-check size, `reserve_scalar_bytes`, and `check_cancel()` before allocating in
     `STRING_TO_ARRAY`, `ARRAY_TO_STRING`, `ARRAY_APPEND`, `ARRAY_PREPEND`, `ARRAY_CAT`,
     `build_multidim_array`, `UNNEST`, and `GENERATE_SUBSCRIPTS`, and switch `LEFT`/`RIGHT` to
     zero-alloc `char_indices()`.
   - Cap `PreAggJoin::prescan_dim` at `rem / 2`, catch `MemoryBudgetExceeded` in `fold_keyed` to
     fall back cleanly to Grace hash join + spilled aggregate, and keep `run_reagg` reservations
     live across output streaming instead of dropping them on return.

## References

- `refs/datafusion/datafusion/execution/src/memory_pool/pool.rs`, `refs/pebble/batch.go`.

## Outcome

Closed all P1 findings surfaced by the blind BARS re-audit across `txn-core` and `exec-core`:

- **`txn-core`:**
  - Replaced full-table `scan_unguarded`/`scan_committed` (`read_all`) fallbacks in
    `row_id_by_unique_index`, `assert_unique_index_exists`, `lookup_by_scan_unguarded`, and
    `facets_by_scan_unguarded` (`crates/rizzdb-txn/src/txn/read.rs`, `index/read.rs`) with bounded
    streaming projected chunk scans enforcing `check_cancel()`, early exit, lazy blob resolution
    only on matching rows, and metered facet accumulation; deleted the now-unused `facets()` and
    `overlay()` helpers.
  - Charged `undo_bytes` and exact per-row `delete_preimages` heap usage (`Value::heap_bytes()` +
    64 B entry overhead) to `write_mem_guard` in `crates/rizzdb-txn/src/txn/{mod.rs, write.rs}`,
    skipping preimage cache insertion when over the `TxnSpill` budget.
  - Added `file_created: bool` tracking in `IdSpillBuffer` and `RowSpillBuffer`
    (`crates/rizzdb-txn/src/txn/spill.rs`) so `Drop` unlinks partially written `.tmp` files even
    when the first `write_crc_frame` fails.
- **`exec-core`:**
  - Switched `LEFT`/`RIGHT` to zero-allocation `char_indices()` slicing and rewrote
    `ARRAY_TO_STRING` to stream into a metered buffer with pre-checks; added `check_cancel()`,
    `MAX_SCALAR_STRING_BYTES`, and pre-allocation `Reservation`/`reserve_scalar_bytes` checks in
    `STRING_TO_ARRAY`, `ARRAY_APPEND`, `ARRAY_PREPEND`, `ARRAY_CAT`, `build_multidim_array`,
    `UNNEST`, and `GENERATE_SUBSCRIPTS` (`crates/rizzdb-exec/src/{funcs.rs, project_set.rs}`).
  - Capped `PreAggJoin::prescan_dim` at `rem / 2` when spillable, caught `MemoryBudgetExceeded` in
    PK-preserving `fold_keyed` to fall back cleanly to Grace hash join + spilled aggregate, and
    replaced eager `out_batches` materialization in `run_reagg` with `stream_reagg_groups`
    (`std::iter::from_fn`) retaining `Reservation<'a>` until stream drop
    (`crates/rizzdb-exec/src/pre_agg_join/mod.rs`).
- **Verification:** Added 5 permanent regression tests (`id_and_row_spill_buffers_clean_up_tmp_file_on_first_flush_error`,
  `undo_bytes_and_delete_preimages_respect_txn_spill_budget`,
  `fallback_unique_lookup_and_facets_honour_cancel_and_overlay`,
  `left_right_utf8_and_array_funcs_pre_reserve_and_cancel`,
  `stream_reagg_groups_retains_reservation_until_dropped`); `scripts/check-closeout.py --pre-push`
  (`--build-only` 16/16 + `--no-build` 7/7, including 3,897 pg-compat and 433 ORM/psycopg checks)
  passed green.

