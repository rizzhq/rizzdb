---
id: IS-geaw
title: "Fix verify typed error classification, blob IoError false positives, and index/prefilter metering & cancellation"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-geaw — Fix verify typed error classification, blob IoError false positives, and index/prefilter metering & cancellation

## Goal

Eliminate the remaining P0/P1 verification classification, memory-metering, and cancellation gaps
in `index-fmt` and `seg-orch`:

1. **Typed recovery & verify error classification (no false corruption on transient I/O):**
   - Replace string-prefix matching on `RecoveryReport::derived_rebuilt` in `Engine::verify_offline`
     with typed `DerivedRebuildKind::{Corrupted, IoError, Normal}` propagated from
     `seg_store/recovery.rs` (`classify_segment_load_err`), propagating `MemoryBudgetExceeded` and
     `QueryCancelled` directly rather than treating them as corrupt rebuilds.
   - Track blob verification status as `VerifiedBlob::{Ok(FileRef), IoError}` in both online
     `verify` and offline `verify_offline` so a transient read `Error::Io` on `.blb` files emits
     `VerifyFindingKind::IoError` without triggering false `BlobMissing` during cross-structure
     checks; classify `.blb` `Error::StorageCorrupted` scan findings as `BlobCorrupted`.
   - Bind `verify_offline`'s cross-structure read-only transaction to `enter_verify_statement`
     (`VerifyResources`) and meter `verify_bitmap_indexes` working bitmaps via `ReadBudget`.
   - Use `latest_index_def`/`latest_table_def` in online segment verification so recreated/altered
     indexes match their persisted segment headers consistently.
2. **Complete bitmap/JSON/FTS/ordered metering & cancellation:**
   - Meter `SegmentFacetSets::{new, into_filter_candidates_and_dirty}`, `dirty_metered_parts`,
     `reach`, and `facet_candidates_segmented` against `Resources`/`Reservation`, and meter
     `json_bitmap` `match_values` fast paths and `match_range`.
   - Fix `TrackedRoaring::try_insert_range` to roll back newly added bits (preserving pre-existing
     overlapping bits) and reconcile its `MemoryGuard` on budget refusal.
   - Short-circuit `FtsTitleRef::SameAsAll` in `fulltext/eval` to avoid duplicate `subtract_docs`
     allocation, and align `delta.rs` `dirty_by_ts` per-entry overhead (`+ 48`).
   - Return `Result<Option<(..., ReadBudget)>>` from `bitmap_prefilter` / `prefilter_rows` /
     `bitmap_prefilter_with_dirty` so `MemoryBudgetExceeded` and `QueryCancelled` propagate (only
     `NotCovered`/`UnknownIndex` fall back) while keeping candidate bitmaps metered for the full
     scan lifetime across `txn/read.rs` and `ordered.rs`.
   - Meter and poll cancellation in `ordered.rs` `index_entries`, `index_read_row_ids`, and
     chunked `index_rows` (keeping debug-only index entry rechecks out of the statement pool via
     `debug_recheck_index_entries`).

## References

- `refs/rocksdb/db/db_impl/db_impl_open.cc` (separating transient I/O errors from corruption
  during DB open/verify rather than downgrading I/O errors to missing/corrupt files).
- `refs/datafusion/datafusion/execution/src/memory_pool/mod.rs` (RAII reservation ownership
  retained across operator lifetime with atomic rollback on reservation refusal).

## Outcome

- Added `DerivedRebuildKind` and `RecoveryReport::derived_rebuild_kinds` in `rizzdb-log`, wired
  typed error classification through `seg_store/recovery.rs` and `recovery.rs` (propagating
  `MemoryBudgetExceeded` and `QueryCancelled`), and replaced string-based classification in
  `verify/offline.rs` with typed matching.
- Introduced `VerifiedBlob::{Ok(FileRef), IoError}` and shared `enter_verify_statement` across
  online (`verify/mod.rs`), offline (`verify/offline.rs`), and cross-structure (`verify/cross.rs`)
  verification; metered `verify_bitmap_indexes` working bitmaps and classified `.blb`
  `StorageCorrupted` scan errors as `BlobCorrupted`.
- Completed `Reservation` metering and cancellation across `segment/eval.rs`,
  `json_bitmap/eval.rs`, `facets.rs` prefilters, `txn/read.rs`, and `ordered.rs`
  (`index_entries`, `index_read_row_ids`, chunked `index_rows`, `debug_recheck_index_entries`);
  fixed `TrackedRoaring::try_insert_range` rollback, `FtsTitleRef::SameAsAll` short-circuit, and
  `delta.rs` `dirty_by_ts` overhead alignment.
- Added permanent regression tests in `roaring_calibration.rs`, `verify_scrub.rs`, and
  `read_bounds.rs`; verified with `scripts/check-closeout.py --pre-push` and
  `scripts/records.py check`.
