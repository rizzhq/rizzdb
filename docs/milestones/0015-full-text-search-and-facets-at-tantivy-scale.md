---
id: MS-0015
title: "Full-text search and facets at Tantivy scale"
status: active
created: 2026-12-07
---

# MS-0015 — Full-text search and facets at Tantivy scale

## Goal

Bring RizzDB's native full-text search and faceted filtering (`crates/rizzdb-index/src/fts/`) from an
eager in-memory roaring map to Tantivy/Meilisearch-class operational and query performance while
preserving its existing 4–8× advantage on multi-term AND queries and zero-ETL MVCC integration
([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)):

- **$O(\text{terms})$ incremental document updates/deletes** (`ISS-0139`), eliminating the
  $O(|V|)$ full-vocabulary scan in `remove_doc` (`8.70 ms/doc` → `<0.5 ms/doc`).
- **Sub-5 ms cold open** (`ISS-0140`, done) via a lazy disk-backed front-coded term dictionary and
  on-demand posting blocks (`102 ms` → `<5 ms` at 200k docs, `3.66 MiB` heap at 1M docs / 2M terms).
- **Block-Max WAND exact top-K BM25 & zero-clone intersection** (`ISS-0141`), removing the 40k
  candidate truncation cap and closing the 6.3× broad-term (`2.61` vs `0.42 ms`) and 2.8×
  FTS+facets (`1.46` vs `0.53 ms`) gaps against Tantivy.
- **Automaton-guided typo search & SQL FTS predicate** (`ISS-0142`), replacing blind candidate
  probing and $O(|V|)$ scans with a Damerau-Levenshtein-1 automaton + per-block Bloom filter, and
  exposing `FULLTEXT` matching and BM25 ranking directly in SQL over both embedded SQL and pgwire.

## Exit criteria

- **E1 — Lazy disk-backed open (`ISS-0140`, done):** Cold open of a persisted 200k-doc `.fts`
  segment completes in `<5 ms`, and a 1M-doc / 2M-term segment opens with `<10 MiB` FTS heap.
- **E2 — $O(\text{terms})$ incremental updates & deletes (`ISS-0139`):** Removing or replacing a
  document never scans the vocabulary (`O(terms in doc)` for delta docs, `O(1)` tombstone for
  disk-base docs); updating 100 documents on a 200k-doc / ~33k-term FTS index completes in
  `<0.5 ms/doc` while keeping `doc_count`, `total_doc_len`/`avgdl`, `total_hits`, and `matched`
  exact across updates, deletes, and checkpoints.
- **E3 — Exact Block-Max WAND top-K BM25 & zero-clone intersection (`ISS-0141`):** The 40k
  candidate truncation cap is removed; top-K BM25 matches a brute-force full-corpus reference
  scorer identically across randomized tests; on the 200k-doc Probe A suite, warm p50 reaches
  `<0.6 ms` on broad single-term BM25 (`"pro"`) and `<0.7 ms` on FTS + disjunctive facets without
  regressing 2-term/3-term AND (`<0.25 ms`).
- **E4 — Automaton typo search & SQL FTS predicate (`ISS-0142`):** Damerau-Levenshtein-1 typo
  matching uses an automaton without $O(|V|)$ linear scans, reaching `<0.5 ms` warm p50 at 200k
  docs (`33k+` terms) and sub-millisecond on 1M-doc / 2M-term vocabularies; SQL supports querying
  `FULLTEXT` indexes and BM25 ranking over both embedded SQL (`Database::query`) and pgwire
  (`rizzdb-server`).
- **E5 — Verified impact in `rizzdb-demo-shop`:** Live e-shop search, typeahead suggest, typo
  fallback, faceted search, and product update latency are measured and verified on the seeded
  demo catalog with all demo tests passing.

## Protocol

- **200k-doc Probe A FTS + Facets harness (plain release build):** 200,000 products (`title`,
  `description`, `category_id`, `brand`, `price_cents`, `in_stock`; ~33k distinct terms) on a
  column-primary table with `CREATE FULLTEXT INDEX` + bitmap facet indexes. Measure cold open,
  warm p50 (25 repeats) across `fts_rare_single`, `fts_broad_single` (`"pro"`), `fts_2term_and`,
  `fts_3term_and`, `fts_prefix`, `fts_typo` (non-prefix edit distance 1), `fts_plus_facets_counts`,
  and `fts_update_100_docs` (`ms/doc`), comparing before/after and against the Probe A Tantivy
  reference baseline in [perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md).
- **Demo verification (`rizzdb-demo-shop` release build):** Measure search (`"pro"`, `"oled"`,
  `"nordtech oled"`, typo `"ultrabok"` / `"nordtch"`), suggest, faceted search, and admin product
  update latency against the seeded demo catalog and verify end-to-end tests.

