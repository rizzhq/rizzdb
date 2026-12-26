---
id: IS-n3wx
title: "Fix index-fmt FTS/decoder/eval metering, cancel, fuzz inner-CRCs, and seg-orch ResidentMeta/FilePool/read bounds"
status: planned
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
---

# IS-n3wx — Fix index-fmt FTS/decoder/eval metering, cancel, fuzz inner-CRCs, and seg-orch ResidentMeta/FilePool/read bounds

## Goal

Close all 9 P1 findings surfaced by the Round 3 independent blind BARS re-audit across
`index-fmt` and `seg-orch`:

1. **`index-fmt` (5 P1):**
   - Meter FTS query working sets (`TopKState::ties`, merged `PostingList64`, `pos_cache`,
     expansion unions, `LayerPlan::masks`, `matched`) via `Reservation` against `res` in
     `crates/rizzdb-index/src/segment/fulltext/eval.rs`, and pass `res` + `check_cancel()` into
     `overlay_corpus_stats`.
   - Meter `decode_dict_block` and `decode_doc_len_block` (enforcing `count <= DOC_LEN_BLOCK_DOCS`)
     against `MemoryManager` in `crates/rizzdb-index/src/segment/fulltext/format.rs`, and convert
     `merge_json_bitmap_segments` (`json_bitmap.rs`) delta-only `Del` emission to two-pass O(1)-RAM
     streaming matching `segment/merge.rs`.
   - Add cooperative cancellation to `verify_all_blocks` across all three `.seg` readers
     (`bitmap.rs`, `json_bitmap.rs`, `fulltext/format.rs`).
   - Pass `&dyn Resources` into `facet_candidates_segmented` (`segment/eval.rs`) and meter/cancel
     `Vec<RowId>` materialization in both `facet_candidates_segmented` and `bitmap_scan_segmented`.
   - Add inner block CRC patching for `fuzz_idx_bytes` and `fuzz_jbm_bytes` in
     `crates/rizzdb-txn/src/testing/fuzz.rs` and invoke `reader.verify_all_blocks()` in
     `exercise_jbm_segment`.
2. **`seg-orch` (4 P1):**
   - Implement `SegIndexFamily::reader_metadata_bytes` on `BitmapFamily` and `JsonBitmapFamily` so
     all three derived segment families report resident metadata to `MemoryClass::ResidentMeta`.
   - Replace `NoopSegmentCache` / `open_uncached` in spilled base builds (`seg_store/build.rs`,
     `bitmap_segments.rs`, `fts.rs`) and verification (`verify/offline.rs`) with a `FilePool`-backed
     cache-bypassing `SegmentCache` adapter so open `.seg` handles respect `LsmConfig::max_open_runs`.
   - Chunk, meter (`ReadBudget` / `Reservation`), and cancel `Txn::facet_candidates_unguarded`,
     `Txn::committed_matches`, `Txn::index_lookup_unguarded`, `own_json_writes`, and `own_fts_writes`.
   - Thread `cancel` from online `verify_cancellable` through `verify_index_segment_on_vfs` into
     `verify_all_blocks`.

## References

- `refs/tantivy/src/directory/composite_file.rs`,
  `refs/pebble/file_cache.go`,
  `refs/datafusion/datafusion/execution/src/memory_pool/pool.rs`.

