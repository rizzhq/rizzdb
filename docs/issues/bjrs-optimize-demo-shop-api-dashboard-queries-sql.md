---
id: ISS-bjrs
title: "Optimize demo-shop /api/dashboard queries, SQL-pushed funnel, banded low-stock count, and concurrent snapshot execution"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-bjrs — Optimize demo-shop /api/dashboard queries, SQL-pushed funnel, banded low-stock count, and concurrent snapshot execution

## Goal

`GET /api/dashboard` (`ShopApp::admin_dashboard` in `crates/rizzdb-demo-shop/src/admin.rs`) currently takes `169.8 ms` cold (`window=7d`) and has several avoidable query- and endpoint-level inefficiencies:
1. All 8 queries execute strictly sequentially on one thread and each opens an independent snapshot.
2. The storefront funnel query (`ev_sql`, `27.4 ms` on `7d` and much larger on `30d`) fetches every raw `(session_id, user_id, event_type)` event row into Rust (~15k–63k rows) with `NOT LIKE 'order_%'` instead of aggregating in SQL.
3. The orders KPI/series query (`ord_sql`, `5.36 ms`) selects unused column `id` on column-primary `orders` and transfers all raw orders across `2×` window into Rust instead of aggregating in SQL (or dropping unused columns).
4. `low_stock_count` (`SELECT COUNT(*) FROM products WHERE stock <= 10`, `15.2 ms`) walks ~175k ordered-index entries in `idx_products_stock` instead of answering directly from a banded bitmap (`stock BANDS (10)`).

When this issue closes:
- `ord_sql` drops the unused `id` column (and pushes KPI/bucket aggregation into SQL where cleaner/faster without losing exact JSON equivalence).
- The storefront funnel pushes aggregation into SQL (avoiding raw event row materialization and redundant `NOT LIKE 'order_%'` scans while matching exact session/customer/event stage counts).
- `products` carries a banded bitmap on `stock BANDS (10)` (via `CREATE INDEX IF NOT EXISTS idx_products_stock_bands ON products USING BITMAP (stock BANDS (10))`, compatible with both fresh and existing databases) and `admin_dashboard` reads `low_stock_count` through `facet_counts` (sub-millisecond instead of ~15 ms).
- Independent query branches of `admin_dashboard` execute concurrently via `std::thread::scope` over a consistent MVCC snapshot (or concurrent read queries with deterministic trace ordering pushed back onto the request's OTel trace), cutting end-to-end latency from sum-of-queries to max-branch.
- Tests verify exact JSON output parity across `24h`, `7d`, `30d` windows (including live events, cancellations, low stock, and OTel request traces).

## Outcome

- Added snapshot-pinned read facade methods `Database::query_at_with_stats` and `Database::facets_at` in `crates/rizzdb/src/lib.rs` (tested in `crates/rizzdb/tests/session_and_metrics.rs::session_and_connection_read_at_time_travel`).
- Added banded bitmap index `idx_products_stock_bands ON products USING BITMAP (stock BANDS (1, 11))` in `crates/rizzdb-demo-shop/src/seed.rs::ensure_indexes` (applied automatically on both fresh seeds and existing databases). Using `BANDS (1, 11)` rather than `BANDS (10)` matches `band_of(v) = partition_point(|b| b <= v)`: band 0 holds `stock < 1` (out of stock), band 1 holds `1..11` (`1..=10`), and band 2 holds `>= 11`, so querying `stock < 11` (`Bound::Excluded(11)`) aligns exactly on band boundary `11` and resolves via `FacetPath::Bitmap` with `rows_fetched == 0`.
- Rewrote `ShopApp::admin_dashboard` in `crates/rizzdb-demo-shop/src/admin.rs`:
  - Pins one consistent MVCC read snapshot (`self.db.session().begin_read_only()?`, `snap_ts = snap_pin.snapshot().read_ts`) across all 7 independent branches executed concurrently via `std::thread::scope`, then flushes per-branch `QueryTrace` records onto the request thread's OTel context in deterministic order.
  - Pushed orders KPI and bucket aggregation into SQL (`GROUP BY bkt` over `(created_at_ms - prev_start) / bucket_ms`), dropping the unused `id` column and returning `<= 2 * bucket_count` rows instead of all raw orders.
  - Pushed storefront funnel session/event aggregation (`funnel_sess_sql`) and customer aggregation (`funnel_user_sql`) into SQL (`GROUP BY max_stage`, `<= 5` rows each instead of raw event rows).
  - Switched `low_stock_count` from `SELECT COUNT(*) FROM products WHERE stock <= 10` to `self.db.facets_at(snap_ts, &FacetQuery::table("products").filter(col("stock").lt(lit(11))))` (`FacetPath::Bitmap`, 0 row fetches).
- Extended `crates/rizzdb-demo-shop/tests/admin_lifecycle.rs::admin_dashboard_parity_full_editing_and_category_facets` to verify SQL-pushed row bounds (`<= 2 * bucket_count` for orders, `<= 5` for funnel sessions/customers) and `FacetPath::Bitmap` with `rows_fetched == 0` for `low_stock_count` alongside full KPI/bucket/funnel parity across `24h`, `7d`, and `30d`.
- Verified with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (default and `--all-features`), `scripts/check-bench-plain.py`, `cargo test --doc --workspace`, `cargo nextest run --workspace --profile ci` (1521/1521 passed), and `scripts/records.py check`. (`loom` not re-run because `rizzdb-txn`, `rizzdb-lsm`, and `rizzdb-index` are untouched.)


