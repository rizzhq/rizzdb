---
id: ISS-1axs
title: "Prune redundant predicate fetches and project needed columns in index_range_filter_limit"
status: planned
priority: P1
depends: []
created: 2026-12-08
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

