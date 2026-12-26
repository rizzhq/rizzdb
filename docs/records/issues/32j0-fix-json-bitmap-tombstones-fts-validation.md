---
id: IS-32j0
title: "Fix JSON bitmap tombstones, FTS validation/metering, bitmap Resources, and verify/builder bounds"
status: planned
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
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
