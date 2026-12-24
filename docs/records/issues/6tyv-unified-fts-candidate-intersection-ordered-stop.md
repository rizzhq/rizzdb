---
id: IS-6tyv
title: "Unified FTS candidate intersection, ordered-stop prefiltering, and facet integration"
status: done
priority: P1
milestone: MS-0046
depends: [IS-b3s7]
created: 2026-12-24
closed: 2026-12-24
---

# IS-6tyv — Unified FTS candidate intersection, ordered-stop prefiltering, and facet integration

## Goal

Stop bypassing the unified access planner (`choose()`) when a query contains `fts_match(...)`:
treat FTS matched document sets as a first-class candidate set so filtered FTS searches, FTS
typeahead with non-BM25 `ORDER BY ... LIMIT`, and FTS-filtered `COUNT(*)` / `GROUP BY` facets do
not materialize and sort every full-text match.

## Scope

- Intersect FTS `Candidates` with scalar bitmap and JSON-bitmap predicates before row fetches.
- Pass intersected FTS candidates as `Prefilter::Rows` into `Read::Stop` when an ordered index
  satisfies `ORDER BY ... LIMIT` (e.g., `WHERE fts_match(...) AND category_id = ? ORDER BY rating
  DESC, id DESC LIMIT 6`), stopping after `limit + offset` rows plus ties.
- Allow `count_read`, bitmap/JSON-bitmap `GROUP BY` facet pushdown (`IS-b3s7`), and shredded
  `json_projs` to operate over FTS candidate sets instead of disabling them whenever `t.fts.is_some()`.
- Verify exact row, tie-break, `bm25()`, and MVCC overlay equivalence against scan fallback and
  over `pgwire`.

## Outcome

- Added `choose_with_base` and `exact` flag on `Prefilter::Rows` in
  `crates/rizzdb-exec/src/access.rs` (plus own-write filtering and empty-dirty fast path for
  `Prefilter::Rows` in `crates/rizzdb-txn/src/facets.rs` and `crates/rizzdb-txn/src/ordered.rs`).
- Split non-FTS `WHERE` conjuncts into `Fts::non_fts_facts` / `Fts::non_fts_filter`, enabled
  `json_projs` alongside FTS calls (`[columns..., projs..., fts_calls...]`), added
  `fts::resolve_where_candidates`, passed bitmap `within_top_k` into `fts_ranked`, and routed
  non-BM25 FTS queries through `choose_with_base` (`Read::Stop` with `Prefilter::Rows` or narrowed
  `Read::Rows`).
- Enabled FTS candidate intersection in `SelectPlan::count_in_index` (plain, bitmap, and banded
  counts) and `SelectPlan::bitmap_group_counts` (scalar and JSON-bitmap `GROUP BY ... COUNT(*)`).
- Added differential parity + MVCC overlay/snapshot tests in
  `crates/rizzdb-query/tests/fast/sql/fts.rs` and a `pgwire` test in
  `crates/rizzdb-server/tests/suite/pgwire_basic.rs`.
- Verified with `scripts/check-closeout.py --pre-push` (20/20 passed) and local release 10k
  `catalog_bench.py`: `fts_suggest_ordered` `1.47 -> 0.20 ms`, `fts_count_filtered`
  `0.23 -> 0.05 ms`, `fts_facet_maker` `0.41 -> 0.10 ms`, `fts_facet_json` `3.38 -> 0.11 ms`
  (100% SHA-256 parity).

