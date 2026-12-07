---
id: ISS-0141
title: "Block-Max WAND exact top-K BM25 scoring and zero-clone roaring intersection"
status: planned
priority: P1
milestone: MS-0015
depends: []
created: 2026-12-07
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
