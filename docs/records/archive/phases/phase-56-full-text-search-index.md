# Phase 56 — Native Full-Text Search Index (`FtsIndex`) & Roaring-Bitmap Facet Integration (ISS-0027)

- **Status:** Done (2026-12-01)
- **Roadmap item:** ISS-0027 (follow-up SQL `CREATE FULLTEXT INDEX` DDL & persistent MVCC FTS segments split into ISS-0030)
- **Goal:** Add a native, memory-compact inverted roaring-bitmap Full-Text Search index (`rizzdb_index::fts::FtsIndex`, re-exported via `rizzdb`) with text normalization (lowercase, Latin diacritics folding, hyphen/punctuation compound folding so `"wifi"` matches `"Wi-Fi 7"` and `"usbc"` matches `"USB-C"`), prefix matching, Damerau-Levenshtein edit-distance-1 typo tolerance, BM25 relevance ranking, and fast roaring-bitmap intersection with faceted product search — replacing `search_text` and `LIKE '%...%'` full-table scans in `rizzdb-demo-shop`.

## Scope

1. **`rizzdb-index` (`src/fts.rs`, re-exported via `rizzdb-txn` and `rizzdb` facade):**
   - `tokenize(text: &str, emit_parts: bool) -> Vec<String>`:
     - ASCII lowercase + Latin diacritics folding (`á→a`, `č→c`, `ě→e`, `ř→r`, `š→s`, `ž→z`, `ü→u`, `é→e`, `ñ→n`, etc.).
     - Splits on non-alphanumeric boundaries; for hyphenated compounds (`Wi-Fi`, `USB-C`, `2-in-1`, `PCIe-4`), emits both individual parts (`wi`, `fi`) and the joined compound (`wifi`, `usbc`).
   - `FtsIndex`:
     - Inverted `BTreeMap<Box<str>, RoaringBitmap>` posting lists over `u32` document IDs + `title_postings` for 2× BM25 title boost + dense `doc_lengths: Vec<u16>` (2 B/doc) for BM25 (`k1 = 1.2`, `b = 0.75`).
     - `insert_doc`, `remove_doc`, `shrink_to_fit`, `memory_bytes`, `suggest_terms`, and `search` (multi-token AND, prefix expansion via `BTreeMap::range`, Damerau-Levenshtein edit-distance-1 typo fallback, bounded BM25 candidate scoring).
2. **`rizzdb-demo-shop` (`seed.rs`, `shop.rs`):**
   - Removed the redundant `search_text` column from `products` (saving ~140 B/row = ~140 MiB at 1M products).
   - Built `FtsIndex` over `products` on startup; replaced all `search_text LIKE '%...%'` full-table scans in `suggest`, `list_products`, and `compute_facets_with_fts` with `FtsIndex::search` + PK batch lookups (`id IN (...)`) and BM25 ranking.
   - Switched price sort to single-column `price_cents ASC` / `price_cents DESC` so Phase 55's `OrderedIndex` `keep=first/last` triggers on both global and per-category price sorts.
3. **Tests:**
   - Unit tests in `crates/rizzdb-index/src/fts.rs` (`tokenize_folds_diacritics_and_hyphen_compounds`, `fts_matches_hyphenated_prefix_typo_and_ranks_title_first`).
   - End-to-end HTTP API tests in `crates/rizzdb-demo-shop/tests/http_api.rs` verifying `"wifi"` → `"Wi-Fi 7"`, `"nordtch"` typo → `"NordTech"`, BM25 typeahead, and FTS + disjunctive facets.

## Outcome

- Implemented `rizzdb_index::fts::FtsIndex`, `FtsSearchResult`, and `tokenize` (re-exported via `rizzdb-txn` and `rizzdb`).
- Wired `FtsIndex` into `rizzdb-demo-shop`, removing `search_text` and all `LIKE '%...%'` scans.
- Verified with unit tests in `rizzdb-index` and end-to-end HTTP tests in `rizzdb-demo-shop` (`wifi`, `nordtch`, `nordtech oled`, `suggest`).
- Split SQL `CREATE FULLTEXT INDEX` DDL and persistent MVCC FTS storage into ISS-0030.

