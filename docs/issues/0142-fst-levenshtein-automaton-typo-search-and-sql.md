---
id: ISS-0142
title: "FST Levenshtein automaton typo search and SQL FTS predicate syntax"
status: planned
priority: P2
milestone: MS-0015
depends: [ISS-0140]
created: 2026-12-07
---

# ISS-0142 — FST Levenshtein automaton typo search and SQL FTS predicate syntax

## Goal

- In `crates/rizzdb-index/src/fts.rs:620`, typo fallback (edit distance 1) linearly iterates over
  every term in the vocabulary `BTreeMap` ($O(|V|)$), whereas Tantivy evaluates fuzzy queries in
  `0.22 ms` at 200k docs (`33.6k` terms) using an FST + Levenshtein automaton.
- Additionally, `FULLTEXT` indexes can be created via SQL (`CREATE FULLTEXT INDEX`), but querying
  them is currently Rust-API-only (`Database::fts_search`, `FacetQuery::matching`), preventing SQL
  clients over pgwire from using FTS directly.
- Reference: `refs/meilisearch/crates/milli/src/search/fst_utils.rs`, `refs/tantivy/src/query/fuzzy_query.rs`.
- When closed: typo matching intersects a Levenshtein automaton with the FST term dictionary in
  sub-millisecond time independent of vocabulary size, and SQL supports querying a `FULLTEXT`
  index (e.g., `MATCH` / `fts_match` predicate + `bm25` ranking) over both embedded SQL and pgwire.
