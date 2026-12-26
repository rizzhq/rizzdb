---
id: IS-32j0
title: "Fix JSON bitmap tombstones, FTS validation/metering, bitmap Resources, and verify/builder bounds"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-32j0 — Fix JSON bitmap tombstones, FTS validation/metering, bitmap Resources, and verify/builder bounds

## Goal

Close every P1 finding surfaced by the blind BARS re-audit across `index-fmt` and `seg-orch`:

1. **`index-fmt`:**
   - Remove empty `PMap` entries in `JsonBitmapDelta::apply_key_signed`
     (`crates/rizzdb-index/src/segment/json_bitmap.rs`) so tombstones never leak or underflow
     `approx_bytes`.
   - Maintain a cumulative `MemoryGuard` across multi-entry `decode_key_block_entries` and
     resident segment metadata bitmaps (`container.rs` and segment readers).
   - Harden `fulltext/format.rs` & `fulltext/mod.rs`: validate `count > 0`, checked `first_doc_id +
     count - 1`, strictly ascending dict/doc_len keys and non-zero deltas, offset bounds within
     `[8..meta_offset]`, `min_ts <= max_ts`, and meter `decode_positions64_blob` via `MemoryManager`.
   - Wire `&dyn Resources` (`Reservation` + `check_cancel()`) into `BitmapSnapshot::clean_value_counts`
     (`crates/rizzdb-index/src/segment/eval.rs`).
2. **`seg-orch`:**
   - Thread `cancel: Option<&AtomicBool>` into `verify_cross_structures_with_vfs` and block-scan
     loops in `crates/rizzdb-txn/src/verify/`.
   - Route `verify_row_blobs` (`verify/cross.rs`) through `VfsBlobReader` (`FilePool`) and resolve
     blobs once instead of unpooled per-row `vfs.open_read` + double-read.
   - Fix `approx_bytes` in `bitmap_segments.rs` to count `Value::heap_bytes()`, add per-shard
     memory caps + overflow splitting + mid-wave `check_closing()` in parallel bitmap and
     json-bitmap builders, and strengthen `chunked_memory_bound.rs` with high-cardinality strings
     and N-vs-4N scaling checks.

## References

- `refs/tantivy/src/directory/composite_file.rs`, `refs/pebble/file_cache.go`, `refs/roaring-rs/roaring/src/bitmap/serialization.rs`.

## Outcome

- **`index-fmt`:**
  - Fixed `JsonBitmapDelta::apply_key_signed` (`crates/rizzdb-index/src/segment/json_bitmap.rs`) to remove empty `PMap` entries when bitmaps cancel out, preventing tombstone accumulation and `approx_bytes` drift.
  - Added `TrackedRoaring::into_parts` (`tracked_roaring.rs`) and cumulative guarded decoders (`get_candidates_guarded`, `decode_candidates_varint_guarded`, `get_dirty_by_ts_guarded` in `container.rs`) so `decode_key_block_entries` and segment metadata decoding (`bitmap.rs`, `json_bitmap.rs`, `fulltext/format.rs`) hold one cumulative `MemoryGuard` across all bitmaps instead of releasing per-entry.
  - Hardened `fulltext/format.rs` and `fulltext/mod.rs`: validated `min_ts <= max_ts`, non-empty `doc_len_block` (`count > 0`) with checked `first_doc_id + count - 1`, strictly ascending dictionary/doc_len/posting/position doc IDs (`delta > 0`), offset bounds within `[8..meta_offset]`, `entries[0].term == first_term`, and metered `decode_positions64_blob_metered` via `MemoryManager` (removing the unmetered wrapper).
  - Threaded `&dyn Resources` (`Reservation` + `check_cancel()`) into `BitmapSnapshot::clean_value_counts` (`segment/eval.rs`).
- **`seg-orch`:**
  - Threaded `cancel: Option<&AtomicBool>` into `verify_cross_structures_with_vfs` (`verify/cross.rs`, `verify/mod.rs`, `verify/offline.rs`) and replaced unpooled per-row `vfs.open_read` + double-read in `verify_row_blobs` with bounds checks plus a single pooled `ro.resolve_row(raw_row)`.
  - Fixed `BitmapBulkBuilder` (`bitmap_segments.rs`) to charge `Value::heap_bytes() + 64` per distinct key in both `merge_entry` and fallback paths, wrapped `CloseState::closed` in `Arc<AtomicBool>` (`close.rs`) so `BuildContext::closing_checker()` works inside parallel workers, and unified budgeted adaptive wave scheduling (`per_shard_budget` + `overflow_groups` splitting + per-group closing checks) into `seg_store::run_clean_run_waves` shared by `bitmap_segments.rs`, `json_bitmap.rs`, and `fts.rs`.
  - Added permanent regression tests in `json_bitmap.rs`, `fulltext/mod.rs`, `segment/tests.rs`, `verify/cross.rs`, and strengthened `chunked_memory_bound.rs` with high-cardinality strings and `N` vs `4*N` scaling checks.
- **Verification:** `check-closeout.py --pre-push` (`16/16` build + `7/7` run, including `3897/3897` PG 19 compat, `433/433` SQLAlchemy/psycopg, `bench-smoke`, Loom, Shuttle, `check-disallowed`, and `health --check`).
