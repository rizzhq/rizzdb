---
id: IS-3t7y
title: "Fix txn fallback scans, undo/preimage metering, array func pre-reserve, and PreAggJoin fallback"
status: planned
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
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
