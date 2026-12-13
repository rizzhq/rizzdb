---
id: ISS-xctj
title: "Use 64-bit Candidates in FtsHits.matched, FTS within filter, SQL FTS pushdown, and faceted text search"
status: planned
priority: P1
milestone: MS-0029
depends: [ISS-k7nq]
created: 2026-12-13
---

# ISS-xctj — Use 64-bit Candidates in FtsHits.matched, FTS within filter, SQL FTS pushdown, and faceted text search

## Goal

Independent Red-Team Round 17 (Domain 2: Transactions & Indexes) identified silent false negatives
when table `RowId` sequences exceed `u32::MAX` (`> 4_294_967_295`) on tables with `FULLTEXT`
indexes:

1. `FtsHits.matched` and the `within` filter parameter on `fts_search` / `fts_rank_scored` /
   `fts_rank` use 32-bit `RoaringBitmap`.
2. In `Txn::fts_scan_fallback_u64` (`crates/rizzdb-txn/src/fts.rs`), matches with
   `row_id.sequence > u32::MAX` are counted in `total_hits` and returned in `top_docs`, but
   silently dropped from `FtsHits.matched`, and `within` drops all rows with `sequence > u32::MAX`.
3. SQL FTS pushdown (`crates/rizzdb-query/src/sql/fts_pushdown.rs`: `where_matched`, `match_sets`,
   `page_bm`) and faceted text search (`crates/rizzdb-query/src/facets/plan.rs`) consume
   `hits.matched` directly, silently returning 0 rows/counts or `fts_match(...) = false` for
   64-bit `RowId`s.

Replace 32-bit `RoaringBitmap` in `FtsHits.matched`, FTS `within` filters (keeping a zero-cost
u32 fast path when all rows fit in `u32`), SQL FTS pushdown, and faceted text search with the
existing 64-bit `rizzdb_index::Candidates` (`PBitmap`) type, and add regression tests covering
64-bit `RowId` sequences across `fts_search`, `fts_rank_scored`, SQL `WHERE fts_match(...)`,
Top-K `bm25(...)`, and faceted text search.
