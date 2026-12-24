# Phase 63 — Full-Text Matches in Facet Queries, Plural Stemming (ISS-0038)

- **Status:** Done (2026-12-02)
- **Roadmap item:** ISS-0038
- **Goal:** The demo answered a full-text search by taking the 400 best BM25 rows and counting
  facets, filtering, sorting and paging in Rust over that sample: totals and facet counts were
  wrong for any broad query, and later pages did not exist. A search for a category word
  ("laptop") found nothing, because product names do not contain it, so `shop.rs` parsed
  category words out of the query with a hand-kept keyword list (2026-12-02).

## Behavior

**Stemming** (`rizzdb-index/src/fts.rs`): every token, at indexing and at query time, goes
through a light English plural stemmer (after Harman's S-stemmer): `-ies` → `-y` (not `-eies`,
`-aies`); `-sses`, `-xes`, `-zes`, `-ches`, `-shes` drop `-es`; `-s` drops, except after `s`,
`u` or `i`. Only alphabetic tokens of at least 4 letters change. The `.fts` file format is
version 2: a version 1 file (unstemmed terms) does not decode, so the index is rebuilt from the
table on open (Phase 58).

**A full-text match in the facet engine:**

- `FacetRequest::rows` (`rizzdb-index`): a set of row sequences that restricts every count and
  `matched` like a filter. It is intersected with the rows the snapshot can count (one involved
  position's bitmaps and every involved position's dirty rows), so a row the snapshot does not
  see is never counted; a write-set row is counted only if it is in the set.
- `Txn::fts_search(index, query, within, limit)`: the search from a transaction, with the exact
  match set (`FtsHits::matched`) and the rows' ids; `within` restricts the match (BM25 inside a
  set). `Engine::fts_search` calls it.
- `FacetQuery::matching(index, query)` (`rizzdb-query`): the planner reads the match and puts it
  in the request; the `Fetch` and `Scan` paths check it per row. Counts and `matched` are exact
  on all three paths.
- `facet_rows` / `Database::facet_rows(query, columns, order_by, offset, limit)`: the rows a facet
  query selects (filter, selections, match), sorted by `order_by` then `RowId` — or, with an empty
  `order_by` and a match, by BM25 relevance within the selected rows (`Txn::fts_rank`, no full-row
  decode) — paged, with the total. Bounded sorted pages (`offset + limit <= 4096`) keep a Top-K
  heap instead of sorting all candidates; the page's columns are read directly via
  `Txn::fetch_rows_columns` (no bitmap index required, never a full-table scan fallback).

The full-text index holds the latest committed state (Phase 58), not the snapshot's: a row
committed after the snapshot is not counted (it is outside the snapshot's bitmaps), and a row
deleted after it is missing from the match.

**Demo:** products have a `tags` column (the category name and the words that name it,
`CategorySchema::tags`), full-text indexed with the name, brand, color and attributes. A search is
the catalog's facet query with `matching("idx_products_fts", q)`: exact total and facet counts
(`facet_path` `FTS+Bitmap`), and the page from `facet_rows` (relevance by default, or the chosen
sort); category-scoped typeahead (`/api/suggest?category=...`) also uses `facet_rows` instead of
post-filtering a global sample. The query parser (`category_from_query`, `query_category`) and the
400-row sample are gone.

## Tests

- `fts::tests::plurals_stem_to_their_singular_on_both_sides`.
- `facade_and_server::full_text_matches_restrict_facets_and_rows`: counts and `matched` equal to
  brute force on the bitmap, fetch and scan paths, with a residual filter and a selection;
  `facet_rows` sorted and paged, and by relevance.
- `http_api`: "Laptops" lists laptops (via `tags`), the search's brand counts add up to its total.

## Outcome (1,000,000 products, `--release`, local)

| Search | Before | After |
| --- | --- | --- |
| "laptops" | category parser; full text found nothing | **189,878 hits (exact), 48–52 ms** |
| "nordtech oled" | total of a 400-row sample when filtered | **12,457 (exact), 10 ms** |
| "laptops" + brand NordTech | counts over ≤ 400 rows | **32,528 (exact), facets per brand** |
| "laptop", sort by price, page 50 | not reachable (sample) | **87–90 ms** |

Not addressed: no phrase search (the index has no positions); the facet counts of a category
with selections are still the slow disjunctive case (ISS-0035).
