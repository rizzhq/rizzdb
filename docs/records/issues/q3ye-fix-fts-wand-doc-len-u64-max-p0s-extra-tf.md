---
id: IS-q3ye
title: "Fix FTS WAND doc_len/u64::MAX P0s, extra_tf metering, verify cancellation, and FtsDelta overlay budget"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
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

## Outcome

Closed all 2 P0 and 3 P1 findings from the Round 2 blind BARS re-audit across `index-fmt` and
`seg-orch`:

- **`index-fmt`:**
  - Validated decoded `DocLenBlock` `(first_doc_id, last_doc_id)` against `self.meta.doc_len_dir[idx]`
    (and rejected empty dense/sparse blocks or range overflow) in
    `FtsSegmentReader::read_doc_len_block_uncached` (`crates/rizzdb-index/src/segment/fulltext/format.rs`).
  - Replaced exclusive `sub_end = ...min(end_id.saturating_add(1))` with inclusive `sub_last`
    (plus `sub_last.checked_add(1)` advance and inclusive `block_slice(..., end_incl)`) across all
    three `DocLenBlock::Dense` WAND loops (`crates/rizzdb-index/src/segment/fulltext/eval.rs`),
    eliminating the uninterruptible infinite loop on `doc_id == u64::MAX`.
  - Metered `extra_tf` cumulatively alongside `bm` via `MemoryGuard` (`MemoryClass::Query`) and
    `decode_candidates_varint_guarded` in `decode_posting64_blob`
    (`crates/rizzdb-index/src/segment/fulltext/mod.rs`), removing the unused unguarded
    `decode_candidates_varint` wrapper from `segment/container.rs`.
- **`seg-orch`:**
  - Bound `VerifyResources` (RAII `MemoryGuard` on `MaintenanceRecovery` + optional
    `Arc<AtomicBool>` cancel flag) onto `verify_cancellable`'s read-only snapshot via
    `ro.enter_statement(...)`, added `Engine::verify_cancellable_arc` (wired into
    `crates/rizzdb-server/src/protocol/control.rs`), propagated `cancel` and `Error::QueryCancelled`
    through all four cross-structure index verifiers in `crates/rizzdb-txn/src/verify/cross.rs`,
    and replaced unbounded `clean_value_counts` enumeration in `verify_bitmap_indexes` with
    bounded live-row reconciliation + per-sample `FacetSelect` probes (`counts: Vec::new()`).
  - Metered the in-memory `FtsDelta` overlay in `fts_exec_snapshot` (`crates/rizzdb-txn/src/fts.rs`)
    against `self.statement()` via `Reservation`.
- **Verification:** Added permanent regression tests
  `fts_wand_u64_max_doc_len_dir_mismatch_and_extra_tf_metering` and
  `verify_high_cardinality_bitmap_cancel_and_fts_overlay_budget`;
  `scripts/check-closeout.py --pre-push` (`--build-only` 16/16 + `--no-build` 7/7) passed green.
