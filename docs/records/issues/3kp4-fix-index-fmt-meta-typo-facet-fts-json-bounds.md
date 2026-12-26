---
id: IS-3kp4
title: "Fix index-fmt meta/typo/facet/FTS/JSON bounds and seg-orch fetch/own-write/verify-error P1s"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-3kp4 — Fix index-fmt meta/typo/facet/FTS/JSON bounds and seg-orch fetch/own-write/verify-error P1s

## Goal

Fix all Round 4 independent blind BARS P1 findings in `index-fmt` (5 P1) and `seg-orch` (5 P1):

- **`index-fmt` P1 #1:** Meter raw `meta_bytes` read in `open_segment` and directory vectors (`add_blocks`, `del_blocks`, `level_trees`, `doc_len_dir`, `dict_dir`) during `decode_meta` / `decode_json_meta`.
- **`index-fmt` P1 #2:** Fix FTS `collect_typos` `> 30` B & non-ASCII edit-distance-1 fallback, cap and meter `names` & `seen_blocks`, add `res.check_cancel()` across edit and delta loops, and make multi-layer ASCII selection deterministic and consistent with `single_clean_base`.
- **`index-fmt` P1 #3:** Meter `e_by_key` `DenseCandidates`, cumulative `columns` maps, and dirty-recheck/own-write insertions in `facet_counts_segmented`.
- **`index-fmt` P1 #4:** Meter `filter_phrases64` concurrent peak, pre-charge union/intersection bitmaps in `build_resolved_token64`/`search_inner`, and poll `res.check_cancel()` in outer block-pruning loops of `score_single_tier64` and `score_multi_on_base64`.
- **`index-fmt` P1 #5:** Meter `JsonBitmapSnapshot::match_values` (`uncertain`/`hits` with retained reservation) and add `res.check_cancel()` inside `live_del` sweeps in `collect_matching_path_values`.
- **`seg-orch` P1 #1:** Chunk, meter (`ReadBudget`), and cooperatively cancel `fetch_rows_columns_with_json`, charge chunk 1 and empty-projection `ids` in `fetch_from_store_with_json`, and meter `lookup_by_scan_unguarded`.
- **`seg-orch` P1 #2:** Meter (`ReadBudget`) and cancel `own_rows_cow` and `own_rows_for_plan` in `facets.rs`.
- **`seg-orch` P1 #3:** Chunk, meter (`ReadBudget`), and cancel `fts_search` row fetches & blob resolution, and retain caller `ReadBudget` for `own_fts_writes` and `own_json_writes`.
- **`seg-orch` P1 #4:** Meter `DenseCandidates`, facet/group maps, and candidate bitmaps in `json_bitmap.rs`.
- **`seg-orch` P1 #5:** Propagate both `Error::QueryCancelled` and `Error::MemoryBudgetExceeded` in `verify/cross.rs` instead of recording false `IndexMismatch`/`BlobCorrupted` findings.

## References

- `refs/tantivy/src/directory/composite_file.rs`: bounded metadata loading and deterministic segment block verification.
- `refs/pebble/file_cache.go`: pooled file handles and resource-bounded background/online verification.

## Outcome

Fixed all 10 Round 4 independent blind BARS P1 findings across `index-fmt` (5 P1) and `seg-orch` (5 P1), and deduplicated JSON bitmap facet/group count setup helpers so `seg-orch` `Det-Struct` improved from 6.2 baseline to **6.3**:

- **`index-fmt` P1 #1:** `open_segment` in `crates/rizzdb-index/src/segment/container.rs` reserves raw `meta_bytes` via `MemoryManager::reserve_hard(MemoryClass::Query, ...)`; `get_key_block_dir`, `decode_meta` (`bitmap.rs`, `fulltext/format.rs`), and `decode_json_meta` (`json_bitmap.rs`) meter decoded block/level/doc-len/dict directories against the segment `MemoryGuard`.
- **`index-fmt` P1 #2:** Added char-level `is_damerau_lev1_chars` in `crates/rizzdb-index/src/fts/automaton.rs`; rewrote `collect_typos` in `crates/rizzdb-index/src/segment/fulltext/eval.rs` with bounded lexicographical top-`MAX_TYPO_EXPANSIONS` `BTreeSet` metering, single-block streaming per segment (removing unbounded `seen_blocks`), char-level fallback for `> 30` B & non-ASCII tokens across both `Seg` and `Delta` layers, and `res.check_cancel()?` polling.
- **`index-fmt` P1 #3:** Added `DenseCandidates::estimated_bytes`/`heap_bytes` in `crates/rizzdb-index/src/pbitmap.rs` and metered `e_by_key` `DenseCandidates`, cumulative `columns` maps, and dirty-recheck/own-write insertions in `facet_counts_segmented` (`crates/rizzdb-index/src/segment/eval.rs`) with `res.check_cancel()?`.
- **`index-fmt` P1 #4:** Pre-charged union/intersection bitmaps in `search_inner`, `build_resolved_token64`, `intersect_resolved64`, and `intersect_with_filter64`, metered `filter_phrases64` concurrent peak, and added periodic `res.check_cancel()?` polling in all outer block-pruning loops of `score_single_tier64` and `score_multi_on_base64`.
- **`index-fmt` P1 #5:** Metered `JsonBitmapSnapshot::match_values` (`uncertain`/`hits` via `Reservation`) and added `res.check_cancel()?` in `live_del` and `path_del_entries` sweeps of `collect_matching_path_values` (`crates/rizzdb-index/src/segment/json_bitmap.rs`).
- **`seg-orch` P1 #1:** Charged empty-projection `ids` and chunk 1 in `fetch_from_store_with_json`, chunked/metered/cancelled `fetch_rows_columns_with_json`, and metered `lookup_by_scan_unguarded` (`crates/rizzdb-txn/src/index/read.rs`).
- **`seg-orch` P1 #2:** Metered (`ReadBudget`) and cooperatively cancelled `own_rows_cow` and `own_rows_for_plan` with caller-retained budgets across all 6 call sites in `crates/rizzdb-txn/src/facets.rs`.
- **`seg-orch` P1 #3:** Retained caller `ReadBudget` in `own_fts_writes` and `own_json_writes`; chunked, metered, and cooperatively cancelled `fts_search` row fetches and blob resolution in `crates/rizzdb-txn/src/fts.rs`.
- **`seg-orch` P1 #4:** Metered candidate bitmaps, `DenseCandidates`, and cumulative facet/group count maps in `crates/rizzdb-txn/src/json_bitmap.rs`, extracting shared `prepare_json_count_sets`, `clean_path_counts_budgeted`, `add_budgeted_count`, and `for_each_recheck_and_own_json` helpers.
- **`seg-orch` P1 #5:** Added `is_verify_abort_err` (`QueryCancelled | MemoryBudgetExceeded`) in `crates/rizzdb-txn/src/verify/cross.rs` so resource exhaustion aborts cross-verification instead of recording false `IndexMismatch`/`BlobCorrupted` findings.
- **Verification:** Added permanent regression tests `fts_meta_budget_long_non_ascii_typos_and_search_bounds`, `verify_cross_structures_propagates_memory_budget_exceeded`, and `seg_orch_and_index_fmt_bounds_and_cancel_regression`. Full `scripts/check-closeout.py --pre-push` passed **21/21** (`xtask check-disallowed`, `xtask health --check` with `seg-orch` at `6.3`, clippy, nextest, `bench-smoke`, `pg-regress` 3,862/0, `pgwire` 35/0, SQLAlchemy/psycopg 433/0).

