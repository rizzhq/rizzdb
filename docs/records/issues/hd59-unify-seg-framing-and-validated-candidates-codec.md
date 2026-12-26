---
id: IS-hd59
title: "Unify .seg framing and validated Candidates codec, delete unmetered Roaring decode, and wire Resources in json_bitmap"
status: done
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-25
adrs: [ADR-0083]
closed: 2026-12-26
---

# IS-hd59 — Unify .seg framing and validated Candidates codec, delete unmetered Roaring decode, and wire Resources in json_bitmap

## Goal

Eliminate the 3× copy-pasted `.seg` framing divergence in `rizzdb-index` that caused Finding #4 in
[`2026-12-25-bars-baseline.md`](../reviews/2026-12-25-bars-baseline.md) (and pay down `index-fmt`'s
1,900 shared-shingle DRY hotspot ahead of `MS-0043` vector segments):

1. Extract a single shared `.seg` container/framing/writer/reader + single validated `Candidates`
   codec used by `bitmap.rs`, `json_bitmap.rs`, and `fulltext/{format,mod}.rs`, enforcing
   `rb.max() < 1 << 16` and strictly ascending `hi` in one place (fixing the `fulltext/mod.rs:1021`
   debug panic / release silent `doc_id` corruption bug).
2. Wire `TrackedRoaring` / `validate_and_deserialize_roaring_metered` into all production segment
   decoders and **delete** the unmetered `validate_and_deserialize_roaring` twin so callers cannot
   silently bypass memory accounting.
3. Thread `&Resources` (`check_cancel()` + `reserve()`) through `JsonBitmapSnapshot::match_range`
   and `clean_path_counts` (`segment/json_bitmap.rs:2780,2880`) and segment evaluators.
4. Patch inner posting/dict block CRCs in `fuzz_fts_bytes` so `fts_decoder` fuzzing reaches
   `decode_candidates` and add tight-pool / cancellation tests for `json_bitmap`.

## References

- `docs/records/reviews/2026-12-25-bars-baseline.md` (Finding #4).
- `refs/tantivy/src/directory/composite_file.rs`, `refs/roaring-rs/roaring/src/bitmap/serialization.rs`.

## Outcome

Consolidated all three derived-index `.seg` families (`Bitmap`, `JsonBitmap`, `Fulltext`) onto one
container framing module and one validated, metered 64-bit `Candidates` Roaring codec (recorded in
an amendment to `ADR-0083`):

1. **Unified `.seg` framing & single VFS open (`crates/rizzdb-index/src/segment/container.rs`):**
   Extracted `SegWriter` (fixed 64 KiB buffer, zero `// mem-bounded:` markers), `open_segment`
   (the sole `vfs.open_read` in `rizzdb-index`), `read_crc_block`, `decode_validated_roaring_chunk`,
   fixed-width (`put_candidates`/`get_candidates`) and varint
   (`encode_candidates_varint`/`decode_candidates_varint`) `Candidates` codecs, `dirty_by_ts`, and
   key-block directory/payload helpers. Migrated `bitmap.rs`, `json_bitmap.rs`, and
   `fulltext/{mod,format}.rs` onto `container.rs`, eliminating the FTS `rb.max() >= 2^16` /
   unsorted-`hi` divergence and deduplicating `JsonBitmapSnapshot`, `BitmapDelta`, `FtsBytesCursor`,
   and `PBitmap::or`/`xor`.
2. **Deleted unmetered Roaring decode:** Removed `validate_and_deserialize_roaring` (`rizzdb-index`)
   and `Candidates::set_chunk_bytes` (`pbitmap.rs`), added `SegmentCache::memory() -> Arc<MemoryManager>`,
   and routed every production segment metadata and block/posting Roaring decode through
   `validate_and_deserialize_roaring_metered` (`MemoryClass::Query` so transient decoding works both
   when `block_cache` is disabled and during WAL recovery while `replay_guard` holds
   `MaintenanceRecovery`).
3. **`Resources` enforcement in `JsonBitmapSnapshot`:** Threaded `&dyn Resources` (`check_cancel()`
   + RAII `Reservation`) through `collect_matching_path_values`, `match_values`, `match_range`, and
   `clean_path_counts`, wired `self.statement().get()` in `rizzdb-txn/src/json_bitmap.rs`, and added
   `json_snapshot_enforces_resources_budget_and_cancellation` covering tight open budget, tight
   query reservation with zero leak, and cancellation.
4. **FTS inner-CRC fuzzing & regression tests:** Added `patch_fts_inner_block_crcs` and direct
   `decode_posting64_blob`/`decode_positions64_blob` fuzzing in `crates/rizzdb-txn/src/testing/fuzz.rs`
   plus `fts_decode_posting_rejects_chunk_value_ge_65536`,
   `fts_decode_posting_rejects_unsorted_or_duplicate_hi`, and
   `fts_decode_posting_enforces_memory_budget`.
5. **Structural delta (`cargo xtask health --subsystem index-fmt`):**
   `Prod LOC 15,637 -> 15,163`, `Files >1.5k 4 -> 3` (`bitmap.rs` down to `1,374`), `dup_intra`
   `26.4% -> 20.8%` (`-5.6pp`, exceeding `MS-0049` exit criterion `-5.0pp`), `direct_vfs_handles`
   `4 -> 1`, `mem_bounded` `50 -> 50`, `Det-Struct` `4.3 -> 5.0`.
6. **Verification:** `cargo nextest run -p rizzdb-index -p rizzdb-txn --profile ci` (`473/473`),
   `RIZZDB_FUZZ_SMOKE_SECS=2 cargo nextest run --cargo-profile release-checked -p rizzdb-txn --test fast -E 'test(/fuzz_corpus_(fts|jbm|idx)_decoder/)'` (`3/3`),
   and `scripts/check-closeout.py --pre-push` all passed.
