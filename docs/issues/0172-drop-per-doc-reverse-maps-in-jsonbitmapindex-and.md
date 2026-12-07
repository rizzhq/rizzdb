---
id: ISS-0172
title: "Drop per-doc reverse maps in JsonBitmapIndex and stream JSON GROUP BY aggregates"
status: done
priority: P0
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0172 — Drop per-doc reverse maps in JsonBitmapIndex and stream JSON GROUP BY aggregates

## Goal

After `ISS-0169`/`ISS-0170` shipped `products.specs JSON NOT NULL` with `CREATE INDEX idx_products_specs ON products USING BITMAP (specs)`, deploying the 1,000,000-product `rizzdb-demo-shop` container inside Cloud Run's 512 MiB memory limit failed with OOM on startup, and wide `GROUP BY specs->>'processor', specs->>'ram'` queries combined with a scalar bitmap filter (`WHERE category_id = 1 AND in_stock = true`) exceeded the per-query memory budget (`503`).

Root causes:
1. `JsonBitmapIndex` maintained per-document reverse maps (`doc_entries: HashMap<u32, Vec<(String, Value)>>` and `overflow_paths_by_doc: HashMap<u32, Vec<String>>`) solely for `remove_doc`. On 1M documents × 11 specs each, `decode()` allocated ~11M `String` + `Value` entries (~900 MiB RAM) for an index whose actual roaring bitmaps are only ~20 MiB.
2. `try_plan_json_subcol_scan` deferred to `exec_agg_from_rows` whenever any scalar index (`Scan::Bitmap`) matched a plain `WHERE` conjunct, causing wide aggregations over JSON subcolumns to materialize every matching full JSON row into a `Vec<Vec<Value>>` instead of streaming shredded subcolumns in constant memory.

## Behavior

- Remove `doc_entries` and `overflow_paths_by_doc` from `JsonBitmapIndex` (`crates/rizzdb-index/src/json_bitmap.rs`); `PathBitmap::remove_doc` clears `doc_id` directly across bounded tracked paths/values and maintains `type_mask`. `decode()` reads roaring bitmaps straight into `paths` with zero per-document allocations; `insert_doc_pairs_with_caps` avoids cloning existing path keys/values.
- In `try_plan_json_subcol_scan` (`crates/rizzdb-query/src/sql/json_pushdown.rs`), for aggregate / `GROUP BY` queries (`!aggs.is_empty() || !effective_group_by.is_empty()`), only defer to `exec_plain` for selective primary-key point lookups (`Scan::RowPoint` / `Scan::RowPoints`), allowing column-primary shredded JSON subcolumn streaming (`exec_agg_with_json_pushdown`) with bounded `O(groups)` memory.

## Tests

- `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `scripts/records.py check`.
- `cargo nextest run -p rizzdb-index -p rizzdb-query --profile ci` (218/218 passed) and `cargo nextest run -p rizzdb-demo-shop` (13/13 passed).
- Local 1,000,000-product `rizzdb-demo-shop` release measurement with Cloud Run `MALLOC_*` settings and 50,000-product SQL `GROUP BY specs->>'processor', specs->>'ram'` measurement.

## Outcome

Removed `doc_entries` and `overflow_paths_by_doc` from `JsonBitmapIndex` and enabled streaming `JsonSubcolPlan` for aggregate / `GROUP BY` queries over JSON subcolumns:

- **1,000,000-product `rizzdb-demo-shop` measurement (release, Cloud Run `MALLOC_*`):**
  - Cold open time dropped from `2,803 ms` to **`258.5 ms`** (>10× faster).
  - Steady RSS after open dropped from **>512 MiB OOM** to **`69.7 MiB`** (peak **`79.4 MiB`**).
  - Total disk footprint: `215.0 MiB` (`.jbm` file: `20.0 MiB`).
  - Live latencies on 1M rows: `/api/categories` `11.5 ms`, `/api/products?category=1&s2=32+GB&b1=true` `41.0 ms`, `/api/products?q=OLED` `65.4 ms`, `/api/products/1` `4.0 ms`.
- **Streaming JSON `GROUP BY` (`50k` scale):**
  - `SELECT specs->>'processor', specs->>'ram', COUNT(*), AVG(price_cents) / 100.0 FROM products WHERE category_id = 1 AND in_stock = true GROUP BY ...` completed in **`28.4 ms`** with zero RSS bump (`30.5 MiB` RSS / `30.5 MiB` peak).
- All lints (`fmt`, `clippy`, `check-disallowed`, `cargo doc`, `records.py check`) and test suites (`rizzdb-index`, `rizzdb-query`, `rizzdb-demo-shop`) pass.
