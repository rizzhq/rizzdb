---
id: ISS-xctj
title: "Use 64-bit Candidates in FtsHits.matched, FTS within filter, SQL FTS pushdown, and faceted text search"
status: done
priority: P1
milestone: MS-0029
depends: [ISS-k7nq]
created: 2026-12-13
closed: 2026-12-14
adrs: [ADR-0046]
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

## Behavior

1. **`Candidates::to_u32` fast path (`crates/rizzdb-index/src/pbitmap.rs`):**
   - When all entries fit in chunk `0` (`seq < 65_536`), clones chunk `0` directly instead of
     iterating element-by-element.
2. **64-bit `FtsHits.matched` and `within: Option<&Candidates>` (`crates/rizzdb-txn/src/fts.rs`):**
   - Changes `FtsHits.matched` from `RoaringBitmap` to `rizzdb_index::Candidates`.
   - Changes `within` on `Txn::fts_search`, `Txn::fts_rank_scored`, `Txn::fts_rank_scored_with_ties`,
     and `Txn::fts_rank` from `Option<&RoaringBitmap>` to `Option<&Candidates>`.
   - Keeps a zero-cost `u32` fast path on the live/overlay/u32-fallback paths (converting `within`
     via `Candidates::to_u32()` only when `Some` and wrapping `res.matched` via container-level
     `Candidates::from_u32` only when `need_matched` is `true`).
   - Fixes `Txn::fts_scan_fallback_u64` to check full 64-bit `orig_within.contains(row_id.sequence)`
     and populate 64-bit `Candidates` for `matched` without dropping sequences `> u32::MAX`.
3. **`Reader` trait, SQL FTS pushdown, and faceted text search (`crates/rizzdb-query/`):**
   - Updates `Reader::{fts_search, fts_rank_scored, fts_rank_scored_with_ties, fts_rank}` and
     implementors (`Txn`, `PgCatalogReader`, `VirtualReader`) to take `Option<&Candidates>`.
   - Updates `crates/rizzdb-query/src/sql/fts_pushdown.rs` (`match_sets`, `page_bm`,
     `where_matched`, `eval_fts_override`, `exec_fts_agg_from_batches`) to operate directly on
     64-bit `Candidates` (eliminating `u32::try_from` truncation).
   - Updates `crates/rizzdb-query/src/facets/plan.rs` (consumes `hits.matched` directly without
     `from_u32`) and `crates/rizzdb-query/src/facets/sort_rows.rs` (passes 64-bit `Candidates`
     directly to `fts_rank` without `to_u32` truncation).

## Tests

- `rizzdb-query`:
  - End-to-end 64-bit `RowId` (`sequence > u32::MAX`, seeded via WAL/recovery or high-sequence
    `RowId` insert path) regression test covering `Txn::fts_search` (`hits.matched` + `within`),
    `Txn::fts_rank_scored` (`within`), SQL `WHERE fts_match(...)`, SQL `ORDER BY bm25(...) DESC
    LIMIT`, SQL `SELECT fts_match(...)`, and `facet_counts` / `facet_rows` with text filter.
- Full `scripts/check-closeout.py --pre-push`.

## Outcome

- Replaced 32-bit `RoaringBitmap` with 64-bit `rizzdb_index::Candidates` in `FtsHits.matched` and
  the `within` parameter of `Txn::{fts_search, fts_rank_scored, fts_rank_scored_with_ties, fts_rank}`,
  `Reader::{fts_search, fts_rank_scored, fts_rank_scored_with_ties, fts_rank}` (and `PgCatalogReader`
  / `VirtualReader` / test harness implementors), SQL FTS pushdown
  (`crates/rizzdb-query/src/sql/fts_pushdown.rs`), and faceted text search
  (`crates/rizzdb-query/src/facets/{plan.rs, sort_rows.rs}`).
- Added an O(1) single-chunk fast path in `Candidates::to_u32` (`crates/rizzdb-index/src/pbitmap.rs`)
  and kept a lazy `u32` fast path in `Txn::fts_exec_snapshot` whenever all visible table rows fit in
  `u32`, while fixing `Txn::fts_scan_fallback_u64` to evaluate full 64-bit `within` membership and
  populate full 64-bit `Candidates` for `hits.matched`.
- Added testing-only `EngineInner::test_advance_table_sequence` (`#[cfg(feature = "testing")]`) and
  end-to-end regression test `sql::fts::fts_64bit_row_ids_end_to_end` verifying `Txn::fts_search`,
  `Txn::fts_rank_scored`, SQL `WHERE fts_match(...)`, SQL Top-K `bm25(...)`, SQL `SELECT fts_match`
  override, SQL aggregate pushdown, and `facets` / `facet_rows` on `RowId.sequence > u32::MAX` both
  live and after checkpoint + reopen.
- Verified via `scripts/check-closeout.py --pre-push` (8/8 steps passed, 1561/1561 tests).


