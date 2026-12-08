---
id: ISS-1axs
title: "Prune redundant predicate fetches and project needed columns in index_range_filter_limit"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-1axs — Prune redundant predicate fetches and project needed columns in index_range_filter_limit

## Goal

When a query uses an ordered index with a residual filter and `ORDER BY ... LIMIT` pushdown (e.g. `SELECT id, sku, ..., specs FROM products WHERE category_id = 3 AND in_stock = true ORDER BY rating_tenths DESC, id DESC LIMIT 24`), `Txn::index_range_filter_limit` currently performs avoidable extra work:
1. With a bitmap prefilter active (`allowed`), `chunk_size = limit * 16 = 384`. After `allowed` retains ~330 matching entries, `index_range_filter_limit` still fetches `predicate_columns` (`in_stock`) for **all ~330 surviving entries** before truncating to `limit` (+ ties) — even when the bitmap prefilter covers the entire residual predicate (so clean rows in `allowed` already satisfy it) or when far fewer than 330 rows need checking to reach `limit`.
2. Final row materialization calls `self.index_rows`, which passes `Projection::Rows` (reading every table column, including unrequested columns such as `tags` on column-primary `products`) instead of projecting only `&plan.needed`.
3. `reader.rs`'s `index_range_filter_limit` wrapper does not record `Counter::RowsFetched`, leaving `db.rizzdb.count.rows_fetched` missing from query profiles.

When this issue closes:
- `bitmap_prefilter` / `index_range_filter_limit` distinguishes exact-covered clean bitmap candidates from rows that still need predicate evaluation (dirty bitmap rows, uncommitted own writes, or partially-covered residual predicates): clean rows whose entire residual predicate is covered by the bitmap prefilter skip redundant `predicate_columns` storage fetches completely.
- When predicate evaluation is still required, `predicate_columns` fetches run in bounded sub-batches sized to the remaining `limit` rather than fetching all ~384 chunk entries up front.
- `index_range_filter_limit` projects only the needed columns (`&plan.needed`) via `fetch_from_store` + `merge_batch` instead of `Projection::Rows`, returning a `Batch` directly (matching `index_range_keep_columns`).
- `reader.rs` records `Counter::RowsFetched` for `index_range_filter_limit`.
- Tests verify correctness (including uncommitted inserts/updates/deletes, dirty bitmap rows, ties at the `LIMIT` cut, partial vs. full bitmap coverage), reduced `block_cache_hits`/`misses` and column reads on column-primary tables, and accurate `Counter::RowsFetched`.

## Outcome

- Added `FacetSets::into_filter_candidates_and_dirty` (`crates/rizzdb-index/src/facets.rs`) and `Txn::bitmap_prefilter_with_dirty` (`crates/rizzdb-txn/src/facets.rs`) exposing the dirty bitmap set alongside conservative candidates so committed rows in `candidates \ dirty` are recognized as exact bitmap matches (`ADR-0008`).
- Updated `bitmap_prefilter_scan` (`crates/rizzdb-query/src/plan.rs`) to return `Option<(BitmapScan, bool)>` indicating whether every top-level residual conjunct is covered by the bitmap prefilter.
- Added shared `Txn::filter_limit_accept_chunk`, `Txn::index_range_filter_limit_columns` (`crates/rizzdb-txn/src/ordered.rs`), and `Txn::scan_range_filter_limit_columns` (`crates/rizzdb-txn/src/txn/read.rs`): skips storage predicate fetches completely for clean committed rows when `prefilter_exact` is true, bounds remaining predicate fetches to sub-batches sized to remaining `limit` (instead of fetching all ~384 chunk entries up front), and projects only `output_columns` (`&plan.needed`) into a `RowId`-ordered `Batch`.
- Wired projected `scan_range_filter_limit_columns` and `index_range_filter_limit_columns` through `Reader` (`crates/rizzdb-query/src/reader.rs`, recording `Counter::RowsFetched`), `VirtualReader` (`crates/rizzdb-query/src/sql/subquery.rs`), and `exec.rs` (`Scan::RowRange`, `Scan::OrderedIndex`, `Scan::OrderedIndexIn`).
- Verification: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (default & `--all-features`), 45/45 `loom` tests, 1520/1521 `ci` nextest + `facet_paths_equal_the_oracle::reference` passing on rerun (unrelated random-seed path-distribution threshold), workspace doctests, 13/13 `scripts/check-bench-plain.py`, 128/128 release differentials (`rizzdb-query`, `rizzdb-txn`), and per-crate checks. New test: `filter_limit_prunes_exact_prefilter_projects_columns_and_counts_rows_fetched` in `crates/rizzdb-query/tests/sql.rs`.


