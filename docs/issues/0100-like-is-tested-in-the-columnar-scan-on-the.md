---
id: ISS-0100
title: "LIKE is tested in the columnar scan on the stored text"
status: done
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0089
created: 2026-12-04
closed: 2026-12-06
---

# ISS-0100 — LIKE is tested in the columnar scan on the stored text

## Goal

- A `LIKE` with a literal pattern over a column of a column-primary table is a residual:
  the scan builds every row's string (an allocation and a copy each) and the executor
  tests it. After ISS-0089 the test itself is a fifth of the statement: in the session's
  [engine comparison](../experiments/engine-comparison.md), `LIKE '%kiba%'` over 1M long
  texts takes 126 ms, of which 107 ms is the scan of the column (DuckDB: 35 ms).
- The same holds for any predicate on a text column that is not a range (`NOT LIKE`,
  `<>`, a function of the text): the class is a text predicate that few rows pass.
- When closed: the scan tests such a predicate on the chunk's stored bytes (a dictionary
  chunk once per entry) and builds only the strings of the rows that pass; the planner
  drops the conjunct from the residual; results equal the residual's on random data.

## Outcome

- Moved `LikePattern` to `rizzdb-core` (`crates/rizzdb-core/src/like.rs`), added `TextFilter`
  (`LIKE` / `NOT LIKE` on `DataType::Text`) and a safe 8-byte SWAR `find_bytes` searcher.
- Added `ValueChunk::select_text`, `ValueChunk::dict_text_matches`, and
  `ValueChunk::select_text_candidates` (`crates/rizzdb-lsm/src/encoding.rs`) plus
  `Zone::may_match_text` (`crates/rizzdb-lsm/src/colblock.rs`):
  - `PLAIN` chunks with `%needle%` run whole-buffer SWAR search across contiguous bytes and
    map byte hits to rows via exponential gallop + binary search on offsets; general `LIKE`
    patterns test slices directly in place with zero allocations for non-matching rows.
  - `DICT` chunks evaluate the pattern once per dictionary entry per row group (cached in
    `LsmColumnScan`'s loaded group across slices) and test packed codes directly.
  - Only matching rows' strings are built, and when the filtered column is not projected
    (`out = None`), zero strings are allocated.
  - `Zone::may_match_text` prunes all-NULL, constant, exact, and prefix-`LIKE` row groups.
- Wired `text_filters` through `LsmColumnScan`, `TableReader::scan_filtered`, `BatchStream`
  (including own-write overlay), `Txn::table_columns_filtered`, `Reader`, and
  `Scan::TableColumns { pushdown, text_pushdown }` (`crates/rizzdb-query/src/plan.rs`),
  dropping pushed `LIKE` / `NOT LIKE` conjuncts from the residual filter.
- Measured on 1M-row `facts` (column-primary, `/dev/shm`, 2-vCPU Linux VM):
  - `SELECT COUNT(*) FROM facts WHERE label LIKE '%fafo%'` (9,947 hits, 23 MiB PLAIN text):
    **194 ms -> 18.65 ms** (10.4x faster; `LIKE '%kiba%'` 0 hits: **17.68 ms**).
  - `SELECT COUNT(*), SUM(score) FROM facts WHERE label LIKE '%fafo%'`: **19.39 ms**.
  - `SELECT id, label FROM facts WHERE label LIKE '%fafo%' LIMIT 10`: **0.18 ms**.
  - `SELECT COUNT(*) FROM facts WHERE label NOT LIKE '%fafo%'`: **25.06 ms**.
  - `SELECT COUNT(*) FROM facts WHERE label LIKE 'item-500%'` (zone-map pruning): **2.19 ms**.
  - `SELECT COUNT(*) FROM facts WHERE pad3 LIKE '%408%'` (8,701-entry DICT): **24.32 ms**.
  - `SELECT COUNT(*) FROM facts WHERE pad4 LIKE '%goxo%'` (200-entry DICT): **8.38 ms**.
- Tests: `select_text_equals_decode_then_filter` (`crates/rizzdb-lsm/src/encoding/tests.rs`),
  `like_pushdown_matches_row_scan_with_overlay_and_nulls` (`crates/rizzdb-query/tests/sql.rs`),
  and unit tests in `crates/rizzdb-core/src/like.rs`.
