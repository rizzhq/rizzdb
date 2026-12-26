---
id: IS-r013
title: "Systemic MeteredBuf I/O, mandatory bitmap Resources, unified verify errors, atomic Step-5b recovery, and SimVfs/alloc oracles"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-r013 — Systemic MeteredBuf I/O, mandatory bitmap Resources, unified verify errors, atomic Step-5b recovery, and SimVfs/alloc oracles

## Goal

Eliminate Round 5 blind BARS findings in `index-fmt` (3 P1) and `seg-orch` (1 P0, 3 P1) systemically via by-construction memory/resource boundaries, a unified verification error taxonomy, atomic Step-5b recovery, and fault-injection/allocator oracles:

1. **By-construction metered `.seg` I/O (`index-fmt` P1 #1):** Change `SegmentFile::read_at` (`crates/rizzdb-index/src/segment/cache.rs`) to reserve raw bytes in `MemoryManager` (`MemoryClass::Query`) before reading and return RAII `MeteredBuf { data: Vec<u8>, _guard: MemoryGuard }`, eliminating unmetered raw block reads across all three `.seg` families (`container.rs`, `bitmap.rs`, `json_bitmap.rs`, `fulltext/format.rs`).
2. **Mandatory `&dyn Resources` on bitmap facets & retained `ReadBudget` across batch merges (`index-fmt` P1 #2, `seg-orch` P1 #3):** Plumb `&dyn Resources` into `SegmentFacetSets::new`, `BitmapSnapshot`, `BitmapSegmentReader::cover_blocks`, and `Txn::facet_sets`; retain `ReadBudget` across `fetch_from_store_with_json` + `merge_batch_with_json` and pre-charge `fetch_rows_columns_with_json` with cooperative `check_cancel()` polling.
3. **FTS eval cancellation & metering (`index-fmt` P1 #3):** Fix the broken `(idx & 0x3ff)` stride in `score_exact_high_tf64`, poll `res.check_cancel()` in `LayerPlan::resolve_prefix` (`Layer::Delta`), and meter intermediate bitmaps in `score_single_token64`.
4. **Unified `verify/` error classification (`seg-orch` P1 #1 & #2):** Introduce a single-authority `VerifyErrorClass` (`Abort | Io | Corruption`) shared across `verify/cross.rs`, `verify/offline.rs`, and `verify/mod.rs` so `QueryCancelled` and `MemoryBudgetExceeded` always abort (never recording false `FileCorrupted` or firing `Event::ScrubCorruption`), `Error::Io` logs `IoError`, and `verify_offline` never discards cross-verification errors.
5. **Atomic per-index Step-5b recovery (`seg-orch` P0):** Refactor `RecoveredSegMap::finalize_step_5b` (`crates/rizzdb-txn/src/seg_store/recovery.rs`) so an `ENOSPC` / `Error::Io` when flushing `seg.active` rolls back any spilled chunk for the same `ts` rather than advancing `replay_from = T` partially.
6. **Systemic CI oracles:** Add a Step-5b `ENOSPC`-at-every-write + chunked-commit + tiny-delta `SimVfs` recovery nemesis test and a `CountingAlloc` heap-divergence + tight-memory `verify`/`verify_offline` oracle.

## References

- `refs/pebble/sstable/reader.go`: bounded block-read buffer lifecycle and corruption vs I/O classification.
- `refs/tantivy/src/directory/composite_file.rs`: metered segment metadata and block verification.

## Outcome

Closed every Round 5 blind BARS defect in `index-fmt` (3 P1) and `seg-orch` (1 P0, 3 P1) via by-construction memory/resource boundaries, unified verification error classification, atomic Step-5b recovery, and permanent CI oracles:

- **By-construction metered `.seg` I/O (`index-fmt`):** Replaced raw `Vec<u8>` reads in `SegmentFile::read_at` (`crates/rizzdb-index/src/segment/cache.rs`) with fixed-capacity `MeteredBuf { data: Box<[u8]>, len, _guard: MemoryGuard }` reserving in `MemoryManager` (`MemoryClass::Cache` with `MemoryClass::Query` fallback when `cache_bytes == 0`) before every VFS read across `container.rs`, `bitmap.rs`, `json_bitmap.rs`, and `fulltext/format.rs`. Also exposed `SegmentCache::evict_all_of_file` (`BlockCache::evict_all_of_file`) so `FtsSegmentReader::drop` evicts all four FTS cache part types (`PART_DICT_BLOCK`, `PART_DOC_LENS`, `PART_POSTING`, `PART_POSITIONS`) and pre-allocated/metered `BitmapSegmentReader::get_level_trees`.
- **Mandatory `&dyn Resources` on bitmap facets & retained `ReadBudget` across batch merges (`index-fmt`, `seg-orch`):** Plumbed `&dyn Resources` and RAII `Reservation` + `check_cancel()` through `BitmapSegmentReader::{range_union, range_union_with_stats, cover_blocks}`, `BitmapSnapshot::{range_candidates, condition_candidates, select_candidates, lookup_pos0}`, `SegmentFacetSets::new`, `facet_counts_segmented`, and `Txn::facet_sets`. Shared one `ReadBudget` across `fetch_from_store_with_json_budgeted` / `fetch_from_store_budgeted` and `merge_batch_with_json` / `merge_batch` (metering output `Vec` slots and per-row own writes with cooperative cancellation polling).
- **FTS eval cancellation & metering (`index-fmt`):** Added per-block and 1,024-step cancellation checks in `score_exact_high_tf64`, 256-term cancellation checks in `LayerPlan::resolve_prefix` (`Layer::Delta`), and extracted `score_title_body_tiers64` with `Reservation` metering for all intermediate `Candidates` in `score_single_token64`.
- **Unified `verify/` error taxonomy (`seg-orch`):** Added single-authority `VerifyErrorClass { Abort, Io, Corruption }` + `classify_verify_err` in `crates/rizzdb-txn/src/verify/mod.rs` and applied it across `verify/mod.rs`, `verify/offline.rs`, and `verify/cross.rs`, eliminating all discarded `let _ = verify_*` calls, propagating `QueryCancelled`/`MemoryBudgetExceeded`/`Closed`/`Poisoned` as `Err`, classifying `Error::Io` as `IoError` (or `FileMissing`/`BlobMissing` when absent), and suppressing `Event::ScrubCorruption` / `corruption_count` on `IoError` and resource aborts.
- **Atomic Step-5b recovery (`seg-orch`):** Updated `RecoveredSegMap::finalize_step_5b` (`crates/rizzdb-txn/src/seg_store/recovery.rs`) to split `seg.spilled` into safe strictly-older spills (`max_ts < active_min_ts`) vs same-timestamp spills (`max_ts >= active_min_ts`), staging them atomically only after `seg.active` flushes and transitioning to `PendingRetry` (discarding unmanifested same-ts `.seg` files while preserving `replay_from < active_min_ts`) on `ENOSPC` / `Error::Io`.
- **Permanent systemic oracles:** Added `seg_enospc_step5b_chunked_commit_atomic_staging_nemesis` (`crates/rizzdb-txn/tests/fast/seg_enospc.rs`) and `index_and_verify_heap_bounds_and_oom_taxonomy_oracle` (`crates/rizzdb-server/tests/alloc_telemetry.rs`).
- **Verification:** `python3 scripts/check-closeout.py --pre-push` passed 21/21 steps (1,889 workspace tests, 3,897 pg-compat, 433 ORM, bench-smoke, clippy, `check-disallowed`, `xtask health --check`).

