---
id: ISS-0142
title: "FST Levenshtein automaton typo search and SQL FTS predicate syntax"
status: done
priority: P2
milestone: MS-0015
depends: [ISS-0140]
created: 2026-12-07
adrs: [ADR-0046, ADR-0052]
closed: 2026-12-09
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

## Behavior

### Part 1 — Automaton-guided typo search & `.fts` v4 block Bloom filter (`ADR-0046` amendment)

- `.fts` format version bumps from v3 (`RZFTS003`) to **v4 (`RZFTS004`)**: each sparse dictionary
  block index entry (`SparseBlockRef`, 128 terms/block) carries a 128-byte (1,024-bit, $k = 5$
  double-hashed) Bloom filter (`BlockBloom`, 1 byte per unique term, ~2.17% false-positive rate).
  Older v3 `.fts` files are rebuilt automatically to v4 on `Engine::open`.
- `DiskFtsSegment::lookup_entry` checks `SparseBlockRef::bloom_may_contain(term)` before touching
  `block_cache` or VFS storage, rejecting ~98% of nonexistent term probes in ~5 ns with zero I/O.
- `crates/rizzdb-index/src/fts/automaton.rs` implements a zero-dependency Damerau-Levenshtein-1
  automaton (`Lev1Automaton`) and zero-allocation neighborhood traversal:
  - Over `DiskFtsSegment`: probes the Damerau-Levenshtein-1 neighborhood against `seg.blocks` +
    `bloom_may_contain` using a stack buffer (zero heap `String` allocations), groups hits by block
    index, reads each surviving block at most once, and filters entries with `Lev1Automaton`.
  - Over in-memory `BTreeMap` deltas: uses bounded prefix ranges and stack-buffer exact probes
    instead of scanning every vocabulary term ($O(|V|)$ eliminated on both disk and memory paths).

### Part 2 — SQL FTS predicate syntax & `bm25()` ranking (`ADR-0052`)

- SQL supports three full-text query forms over single-table `SELECT` (including `WHERE`,
  `ORDER BY`, `GROUP BY`, aggregates, `LIMIT`/`OFFSET`, `EXPLAIN`, and parameterized `$1` queries
  over both embedded SQL and pgwire):
  - `fts_match('index_name', query)` and 1-arg `fts_match(query)` (when the table has a single
    `FULLTEXT` index), returning `Bool`.
  - `MATCH (col1, col2, ...) AGAINST (query)` syntax sugar resolving the table's matching
    `FULLTEXT` index, returning `Bool`.
  - `bm25('index_name', query)`, `bm25(query)`, and 0-arg `bm25()` (bound to the query's `WHERE`
    FTS predicate), returning `Float64`.
- `crates/rizzdb-query/src/sql/fts_pushdown.rs` pushes top-K `WHERE fts_match(...) ORDER BY
  bm25(...) DESC LIMIT k` directly to `Reader::fts_rank_scored` (Block-Max WAND) + projected
  `fetch_rows_columns`, and evaluates residual filters/aggregates over the matched roaring bitmap
  without full table scans.
- `PreparedSql::describe` infers `FTS_MATCH` / `MATCH ... AGAINST` as `Bool`, `BM25` as
  `Float64`, and query parameters as `Text` for PostgreSQL Extended Query compatibility.

## Tests

- Unit tests in `crates/rizzdb-index/src/fts/tests.rs`:
  - `Lev1Automaton` exactness test against `within_edit_distance_one` across deletions,
    insertions, substitutions, adjacent transpositions, and distance-2 negatives.
  - High-cardinality (12k+ terms) disk + delta typo tests verifying same-first-char,
    different-first-char (deletion/substitution/insertion/transposition at index 0), and live-delta
    typo matches with minimal disk block reads.
  - v4 `.fts` round-trip, CRC corruption detection, and v3 → v4 automatic rebuild parity.
- SQL & pgwire integration tests in `crates/rizzdb-query/tests/fast/sql/` and
  `crates/rizzdb/tests/suite/facade_and_server.rs`:
  - `fts_match('idx', ...)`, 1-arg `fts_match(...)`, `MATCH (title, body) AGAINST (...)`,
    `bm25(...)` / `bm25()` ranking, `ORDER BY bm25() DESC LIMIT k` top-K pushdown, residual
    `WHERE` filters, `GROUP BY` / `COUNT(*)` over FTS matches, `EXPLAIN`, parameterized `$1`
    queries, error cases (unknown/ambiguous index), and end-to-end pgwire Simple + Extended Query
    execution.
- Release Probe A 200k-doc benchmark verifying `fts_typo_same_first < 0.5 ms` and
  `fts_typo_diff_first < 0.5 ms`.

## Outcome

- Delivered as specified (amended `ADR-0046`, added `ADR-0052`, updated `README.md`):
  - **Part 1 — `.fts` v4 (`RZFTS004`) + `Lev1Automaton` (`crates/rizzdb-index/src/fts/automaton.rs`,
    `disk.rs`, `mod.rs`):** Added 128-byte (1,024-bit, $k = 5$ double-hashed) per-block Bloom
    filters to `SparseBlockRef` (~1 byte/term, ~2.17% FP) with fast-reject in `lookup_entry`,
    zero-dependency bit-parallel Damerau-Levenshtein-1 NFA (`Lev1Automaton`), and stack-buffer
    zero-alloc neighborhood probing (each surviving disk block read at most once in lexicographic
    order) + bounded `BTreeMap` delta probing.
  - **Part 2 — SQL FTS predicates & `bm25()` pushdown (`crates/rizzdb-query/src/sql/fts_pushdown.rs`,
    `parser.rs`, `describe.rs`, `expr_eval.rs`, `mod.rs`, `reader.rs`):** Implemented
    `fts_match([idx,] query)`, `MATCH (col...) AGAINST (query)`, and `bm25([[idx,] query])` with
    Block-Max WAND top-K pushdown (`ORDER BY bm25() DESC LIMIT k`), residual `WHERE` / `GROUP BY` /
    aggregate / `HAVING` / `DISTINCT` / `EXPLAIN [ANALYZE]` support, `NULL` query handling, and
    `PreparedSql::describe` typing for PostgreSQL Simple & Extended Query over pgwire.
- **Measurements (plain release build, `testing: off`, 200k rows, 32,178 terms, warm p50 / 25 reps):**
  - `fts_typo_same_first` (`"ultrabok"`): **`0.371 ms`** (target `<0.5 ms`).
  - `fts_typo_diff_first` (`"oltrabook"`): **`0.369 ms`** (target `<0.5 ms`).
  - `sql_fts_topk_bm25` (`SELECT id, title, bm25() FROM products WHERE fts_match($1) ORDER BY bm25() DESC LIMIT 20`, 40k hits): **`0.073 ms`**.
  - `fts_broad_single`: **`0.062 ms`**; `fts_plus_facets_counts`: **`0.336 ms`**;
    `fts_update_docs`: **`0.056 ms/doc`**; `fts_mem`: **`434.5 KiB`**.
- **Tests:** `lev1_automaton_matches_reference_distance_one_across_all_edits`,
  `block_filter_automaton_typo_reads_minimal_disk_blocks` (`rizzdb-index`, 11/11 FTS tests),
  `sql::fts::*` (3/3 tests in `rizzdb-query::fast`), `pgwire_sql_fts_search_and_bm25_ranking`
  (`rizzdb::suite`), and all 15/15 `rizzdb-demo-shop` tests.
- **Gate:** Full closeout matrix + hosted CI & `Deploy demo` run at `MS-0015` push.


