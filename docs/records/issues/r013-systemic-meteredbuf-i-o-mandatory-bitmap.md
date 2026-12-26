---
id: IS-r013
title: "Systemic MeteredBuf I/O, mandatory bitmap Resources, unified verify errors, atomic Step-5b recovery, and SimVfs/alloc oracles"
status: planned
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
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
