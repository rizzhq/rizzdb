---
id: ISS-bjrs
title: "Optimize demo-shop /api/dashboard queries, SQL-pushed funnel, banded low-stock count, and concurrent snapshot execution"
status: planned
priority: P1
depends: []
created: 2026-12-08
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

