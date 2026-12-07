---
id: MS-0015
title: "Full-text search and facets at Tantivy scale"
status: planned
created: 2026-12-07
---

# MS-0015 — Full-text search and facets at Tantivy scale

## Goal

Bring RizzDB's native full-text search and faceted filtering (`rizzdb-index/src/fts.rs`) from an
eager in-memory roaring map to Tantivy/Meilisearch-class operational and query performance while
preserving its existing 4–8× advantage on multi-term AND queries and zero-ETL MVCC integration
([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)):

- **$O(\text{terms})$ incremental document updates/deletes** (`ISS-0139`), eliminating the
  $O(|V|)$ full-vocabulary scan in `remove_doc` (`8.70 ms/doc` → `<0.3 ms/doc`).
- **Sub-5 ms cold open** (`ISS-0140`) via a lazy disk-backed FST term dictionary and block postings
  instead of eagerly deserializing the full `.fts` file on open (`102 ms` → `<5 ms` at 200k docs).
- **Block-Max WAND exact top-K BM25 & zero-clone intersection** (`ISS-0141`), removing the 40k
  candidate truncation cap and closing the 6.3× broad-term (`2.61` vs `0.42 ms`) and 2.8×
  FTS+facets (`1.46` vs `0.53 ms`) gaps against Tantivy.
- **FST Levenshtein automaton typo search & SQL FTS predicate** (`ISS-0142`), replacing the
  $O(|V|)$ typo scan and exposing `FULLTEXT` queries directly in SQL.

Exit criteria and a protocol (200k–1M document FTS + facets suite against Tantivy, SQLite FTS5, and
PostgreSQL GIN) are finalized with the user before activating this milestone.
