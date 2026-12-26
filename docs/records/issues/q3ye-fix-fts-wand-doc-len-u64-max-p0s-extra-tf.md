---
id: IS-q3ye
title: "Fix FTS WAND doc_len/u64::MAX P0s, extra_tf metering, verify cancellation, and FtsDelta overlay budget"
status: planned
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
---

# IS-q3ye — Fix FTS WAND doc_len/u64::MAX P0s, extra_tf metering, verify cancellation, and FtsDelta overlay budget

## Goal

Close all 2 P0 and 3 P1 findings surfaced by the Round 2 independent blind BARS re-audit across
`index-fmt` and `seg-orch`:

1. **`index-fmt` (2 P0, 1 P1):**
   - Validate decoded `DocLenBlock` `(first_doc_id, last_doc_id)` bounds against
     `self.meta.doc_len_dir[idx]` in `FtsSegmentReader::read_doc_len_block_uncached`
     (`crates/rizzdb-index/src/segment/fulltext/format.rs`) and guard dense-block indexing in WAND
     scoring loops so corrupt `.seg` files return `Error::CheckpointCorrupted` instead of panicking.
   - Fix the uninterruptible infinite loop on `doc_id == u64::MAX` in all three
     `DocLenBlock::Dense` WAND scoring loops (`crates/rizzdb-index/src/segment/fulltext/eval.rs`)
     caused by `end_id.saturating_add(1)` saturating to `u64::MAX`.
   - Meter `extra_tf` cumulatively alongside `bm` against `MemoryClass::Query` in
     `decode_posting64_blob` (`crates/rizzdb-index/src/segment/fulltext/mod.rs`).
2. **`seg-orch` (2 P1):**
   - Bind `cancel` + memory budget (`ro.enter_statement(...)`) on `verify_cancellable`'s read-only
     snapshot (`crates/rizzdb-txn/src/verify/{mod.rs, cross.rs}`), propagate `Error::QueryCancelled`
     through all four cross-structure index verifiers, and avoid unbounded distinct-value
     materialization in `verify_bitmap_indexes` by probing sampled values directly.
   - Meter the in-memory `FtsDelta` overlay in `fts_exec_snapshot` (`crates/rizzdb-txn/src/fts.rs`)
     against `self.statement()` via `Reservation`.

## References

- `refs/tantivy/src/postings/block_segment_postings.rs`, `refs/roaring-rs/roaring/src/bitmap/serialization.rs`.
