---
id: IS-3kp4
title: "Fix index-fmt meta/typo/facet/FTS/JSON bounds and seg-orch fetch/own-write/verify-error P1s"
status: planned
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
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
