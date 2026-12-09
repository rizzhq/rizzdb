---
id: ISS-0141
title: "Block-Max WAND exact top-K BM25 scoring and zero-clone roaring intersection"
status: done
priority: P1
milestone: MS-0015
depends: []
created: 2026-12-07
adrs: [ADR-0046]
closed: 2026-12-09
---

# ISS-0141 — Block-Max WAND exact top-K BM25 scoring and zero-clone roaring intersection

## Goal

- In Probe A ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), broad single-term
  BM25 (`"pro"`, 20k–29k hits) takes `2.61 ms` on RizzDB vs `0.42 ms` on Tantivy (6.3× slower),
  and FTS + disjunctive facets takes `1.46 ms` vs Tantivy `0.53 ms` (2.8× slower).
- Root causes in `crates/rizzdb-index/src/fts.rs`:
  1. `search()` clones roaring bitmaps per token (`bm |= exact_bm`) and always prefix-expands even
     non-trailing / exact tokens.
  2. BM25 scoring loops over candidates up to a hard `MAX_BM25_CANDIDATES = 40_000` cap calling
     `.contains(doc_id)` per posting bitmap — both slow on broad queries and silently truncating
     relevant hits with higher `doc_id`s.
- Reference: `refs/tantivy/src/query/boolean_query/block_wand_intersection.rs`,
  `refs/tantivy/src/query/boolean_query/block_wand_union.rs`,
  `refs/lucene/lucene/core/src/java/org/apache/lucene/search/WANDScorer.java`,
  `refs/meilisearch/crates/milli/src/search/facet/facet_distribution.rs`.
- When closed: borrow posting bitmaps without cloning when unexpanded, store per-container/block
  max BM25 upper bounds (Block-Max WAND) to skip non-competitive containers without the 40k
  truncation cap, and reach `<0.6 ms` on broad single-term BM25 and `<0.7 ms` on FTS + facets.

## Behavior

- **Block-min document lengths (`WAND_BLOCK_SHIFT = 7`, 128 docs/block):** `FtsIndex` maintains
  `block_min_dl: Vec<u16>` (minimum non-zero `doc_lengths[d]` per 128-doc block) and
  `global_min_dl: u16`, built in $O(N)$ during `open_reader` / `into_index` and updated
  incrementally in `insert_doc` / `remove_doc`.
- **Exact Block-Max WAND top-K BM25 (`crates/rizzdb-index/src/fts/wand.rs`):**
  - Removes `MAX_BM25_CANDIDATES = 40_000`; every matching document across the full corpus is
    eligible for top-K, matching a brute-force full-corpus BM25 reference scorer bit-exactly
    (including descending score and ascending `doc_id` tie-breaking).
  - **Single-token queries:** partition candidates into constant-`tf_weight` tiers (exact title
    `2.4`, exact body `1.2`, expanded title `mult * 1.8`, expanded body `mult`) using roaring
    bitmap algebra instead of per-doc `.contains()`. Lower tiers are pruned in $O(1)$ once the
    top-K heap threshold exceeds `bm25(idf, tier_tf, global_min_dl)`. Within each active tier,
    128-doc blocks whose `bm25(idf, tier_tf, block_min_dl[b]) < worst_score` are skipped via
    `RoaringBitmap::iter().advance_to(block_end)`.
  - **Multi-token queries:** advance per-token roaring block cursors in lockstep over 128-doc
    blocks to compute each block's exact upper-bound `tf_weight` and skip any block whose
    `sum_t bm25(idf[t], block_max_tf[t], block_min_dl[b]) < worst_score`.
- **Zero-clone roaring resolution & prefix expansion (`crates/rizzdb-index/src/fts/mod.rs`):**
  - Unexpanded exact tokens borrow `Arc<RoaringBitmap>` via `TokenBitmap::Shared` without cloning;
    single-token owned bitmaps move directly into `matched`; multi-token intersections intersect
    `&resolved[0] & &resolved[1]` directly without an intermediate clone of `resolved[0]`.
  - When `limit == 0` (e.g. `FacetQuery::matching` facet counts), `title_postings` are not read.
  - Prefix expansion scans dictionary blocks in a single sequential pass (avoiding per-term
    binary searches and repeated cache locks). Tokens with an exact match use the exact posting
    set unless explicitly suffixed with `*` (e.g. `"pro*"`); tokens without an exact match (e.g.
    `"sam"`, `"wirel"`) automatically prefix-expand as before.
  - `FtsIndex::search_top_k` avoids cloning `matched` when only ranked `(doc_id, score)` pairs are
    needed (used by `Txn::fts_rank`).
  - `Candidates::from_u32` (`crates/rizzdb-index/src/pbitmap.rs`) splits `RoaringBitmap` at
    64k-container granularity via portable Roaring framing instead of iterating individual
    document IDs, cutting FTS+facets candidate conversion overhead from ~0.75 ms to ~0.01 ms.

## Tests

- Differential exactness tests in `crates/rizzdb-index/src/fts/tests.rs`:
  - Randomized multi-block corpus (spanning >50,000 doc IDs, exceeding the removed 40k cap, with
    high-`doc_id` short title matches that the old 40k cap silently dropped) asserting exact
    `top_docs` parity (`doc_id` and `score`) against a brute-force reference BM25 scorer across
    single-token, multi-token, prefix (`*` and partial), typo, filtered, and post-mutation queries.
  - Block-min `doc_lengths` maintenance test covering `insert_doc`, `remove_doc` (including
    removing the shortest doc in a block and globally), `open_reader`, and `into_index`.
  - Explicit `*` prefix expansion test (`"pro"` exact vs `"pro*"` prefix + exact).
- Release Probe A 200k-doc benchmark (`rizzdb-experiment fts-probe`) verifying `fts_broad_single
  < 0.6 ms`, `fts_plus_facets_counts < 0.7 ms`, and `fts_2term_and` / `fts_3term_and < 0.25 ms`.

## Outcome

- Delivered as specified (amended `ADR-0046`):
  - `crates/rizzdb-index/src/fts/wand.rs` & `crates/rizzdb-index/src/fts/mod.rs`: removed
    `MAX_BM25_CANDIDATES = 40_000`, added 128-doc `block_min_dl` + `global_min_dl` maintenance,
    and implemented exact tiered + lockstep block-cursor Block-Max WAND BM25 scoring.
  - Added zero-clone `TokenBitmap` borrowing, `FtsIndex::search_top_k` (wired into `Txn::fts_rank`
    and new `Txn::fts_rank_scored`), single-pass `resolve_prefix_postings`, `limit == 0` title-skip,
    exact-first prefix expansion with explicit `*` (`tokenize_query`), and raised
    `MAX_CACHED_DICT_BLOCKS` from 64 to 256.
  - `crates/rizzdb-index/src/pbitmap.rs`: rewrote `Candidates::from_u32` to split `RoaringBitmap`
    at 64k-container granularity via portable Roaring framing instead of per-ID iteration.
- **Measurements (plain release build, `testing: off`, 200k rows, 32,178 terms, warm p50 over 25 repeats):**
  - `fts_broad_single` (`"pro"`, 40k hits): `1.353 ms` → **`0.073 ms`** (18.5× faster; target `<0.6 ms`;
    5.7× faster than Tantivy's `0.417 ms`).
  - `fts_plus_facets_counts` (`"pro"` + 3 disjunctive facets): `1.071 ms` → **`0.351 ms`** (3.05× faster;
    target `<0.7 ms`; 1.5× faster than Tantivy's `0.525 ms`).
  - `fts_2term_and`: `0.132 ms` → **`0.109 ms`**; `fts_3term_and`: `0.101 ms` → **`0.091 ms`**;
    `fts_prefix`: `0.604 ms` → **`0.394 ms`**.
- **Tests:** `block_max_wand_matches_brute_force_exactly_beyond_40k_docs` (50k docs, bit-identical
  to brute-force BM25 across 9 query shapes), `explicit_prefix_star_vs_exact_match`, and
  `candidates_from_u32_handles_array_bitmap_and_run_containers`.
- **Gate:** Local checks (`rizzdb-index` FTS & `pbitmap` suites, `records check`; full closeout
  matrix & hosted CI run at `MS-0015` push).


