---
id: IS-6tyv
title: "Unified FTS candidate intersection, ordered-stop prefiltering, and facet integration"
status: planned
priority: P1
milestone: MS-0046
depends: [IS-b3s7]
created: 2026-12-24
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
