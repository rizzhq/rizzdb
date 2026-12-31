# ADR-0052 — SQL full-text search predicates and bm25() ranking pushdown

- **Status:** accepted
- **Created:** 2026-12-09
- **Related:** [ADR-0046](0046-persistent-full-text-indexes-and-lazy-disk.md) (persistent full-text indexes), [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md) (JSON path pushdown), [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md)
  (zero-dependency SQL frontend)

## Context

`CREATE FULLTEXT INDEX` was already part of SQL DDL, yet querying a full-text index required the
Rust facade (`Database::fts_search`, `FacetQuery::matching`). SQL clients — including pgwire
sessions and the embedded SQL playground — could not filter or rank rows by BM25 from SQL.

## Decision

1. **SQL syntax (two predicate forms + BM25 score function):**
   - `fts_match('index_name', query)` and 1-arg `fts_match(query)` (resolving the table's unique
     `FULLTEXT` index, or failing with `InvalidQuery` if zero or multiple exist) -> `Bool`.
   - `MATCH (col1[, col2...]) AGAINST (query)` parsed directly into `FTS_MATCH_COLS` and resolved
     to the table's `FULLTEXT` index covering those columns -> `Bool`.
   - `bm25('index_name', query)`, `bm25(query)`, and 0-arg `bm25()` (bound to a single `WHERE`
     FTS predicate, returning `0.0` when that predicate's query is `NULL`) -> `Float64`.
2. **Single-table pushdown (`crates/rizzdb-query/src/sql/fts_pushdown.rs`):**
   - Pure top-K queries (`WHERE fts_match(...) ORDER BY bm25(...) DESC LIMIT k [OFFSET o]`, no
     residual filter, `DISTINCT`, or aggregates) execute directly through `Reader::fts_rank_scored`
     (Block-Max WAND) and fetch only the `k + o` winning rows via projected `fetch_rows_columns`
     (`EXPLAIN` prints `FtsIndexScan <idx> query=... top_k=... offset=...`).
   - Queries with residual `WHERE` predicates, `GROUP BY`, aggregates, or `HAVING` intersect `WHERE`
     FTS roaring bitmaps first, fetch only matching rows' projected columns, and compute `bm25()`
     only when referenced.
3. **Extended Query & pgwire typing (`crates/rizzdb-query/src/sql/describe.rs`):**
   - `PreparedSql::describe` infers `FTS_MATCH`/`FTS_MATCH_COLS` as `Bool`, `BM25` as `Float64`,
     and query parameter placeholders (`$1`) as `Text` so PostgreSQL clients work over both Simple
     and Extended Query protocols without casts.

## Alternatives considered

- **PostgreSQL `tsvector` / `to_tsquery` (`@@`) emulation:** Requires separate generated vector
  columns, lexeme types, and a second query grammar that diverges from RizzDB's native index
  tokenizer, prefix `*`, and typo fallback.
- **Table-function syntax (`FROM fts_search(...)`):** Awkward to compose with residual `WHERE`
  predicates, `GROUP BY`, and existing table aliases.

## Consequences

- SQL clients (embedded and pgwire) get native BM25 top-K search, typo tolerance, prefix matching,
  and faceted/aggregated queries over `FULLTEXT` indexes with zero external dependencies and no
  full table scans.
- Multi-table `JOIN`s combining `fts_match` / `bm25` currently return an explicit `InvalidQuery`
  error; extend `fts_pushdown` into the logical planner if joined FTS queries are needed later.
