---
id: ISS-y2gr
title: "Replace duplicated .seg stores with unified SegmentedIndexStore and retryable lifecycle"
status: planned
priority: P1
milestone: MS-0045
depends: [ISS-ra8m]
created: 2026-12-23
---

# ISS-y2gr — Replace duplicated .seg stores with unified SegmentedIndexStore and retryable lifecycle

## Goal

Delete the 3× copy-pasted `.seg` orchestration stores (`bitmap_segments.rs`, `json_bitmap.rs`,
`fts.rs` — 46.1% intra-duplication, `Det-Struct 0.8/10`) and their 3× duplicated `recovery.rs` and
`txn/ddl.rs` paths, replacing them with one generic `SegmentedIndexStore<F: SegmentFamily>` +
object-safe `dyn DerivedIndexStore` (Tantivy `SegmentPlugin`/`SegmentManager` split):

1. Implement `SegmentFamily` adapters for Bitmap, JsonBitmap, and Fulltext and unify all lifecycle
   mechanics in `SegmentedIndexStore<F>`:
   - tiered base-build spill compaction,
   - `close.enter()` gating + chunk-boundary close checks,
   - retryable post-commit build state machine (releasing `SnapshotPin` and buffered deltas during
     backoff; spilling concurrent `> S` deltas during active scans into staged temp `.seg` files;
     setting `st.dropped` before manifest `Remove`),
   - unified Step 5b `ENOSPC` fallback across all 3 families for both delta flushes and
     base-rebuild-on-reopen,
   - `BitmapSnapshot::covers` and dropped-column-table `scrub_step` fixes.
2. Route all `.seg` file reads through the shared `FilePool` (`ISS-ra8m`).
3. Close the remaining `seg-orch` oracle blind spots (`ENOSPC` crash tests across all 3 families
   for delta + base rebuild, and Shuttle/fault tests for post-commit `.seg` build/close) and update
   `tools/xtask/src/health.rs`.
4. Record the `SegmentedIndexStore<F>` architecture in an ADR.

## Done when

- `bitmap_segments.rs`, `json_bitmap.rs`, and `fts.rs` orchestration clones are deleted and
  replaced by `SegmentedIndexStore<F>` + `dyn DerivedIndexStore`.
- `cargo xtask health --subsystem seg-orch` shows `Det-Struct >= 6.5`, intra duplication `< 15%`,
  and `0` oracle gaps.
- All 3 families pass `ENOSPC` crash/rebuild tests, Shuttle/fault build/close tests, and recovery /
  scrub tests.
