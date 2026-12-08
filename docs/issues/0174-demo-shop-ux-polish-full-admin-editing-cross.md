---
id: ISS-0174
title: "Demo shop UX polish, full admin editing, cross-linking, and dashboard drill-down accuracy"
status: done
priority: P2
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0174 — Demo shop UX polish, full admin editing, cross-linking, and dashboard drill-down accuracy

## Goal

Polish the demo e-shop (Storefront, Admin, and Monitoring UI + `rizzdb-demo-shop` API only; no engine changes):

1. **Wall-clock timestamps without milliseconds**: display `HH:MM:SS` (no `.mmm`) for trace/log wall-clock times while keeping millisecond precision on latency measurements (`fmtMs`).
2. **Stable category navigation counts**: do not mutate other categories' product counts in the top category strip when filtering, because filters do not propagate across categories; also skip unnecessary disjunctive `category_id` facet counting in `compute_facets_native` when already scoped to a single category.
3. **Add-to-cart toast with View Cart action**: include a clickable "View cart" button in the toast notification shown when an item is added to the cart.
4. **Remove SQL button from Telemetry Dock**: remove the standalone `SQL` button from the bottom telemetry bar while keeping SQL Workbench accessible from existing traces and logs in Monitoring.
5. **Non-interactive Telemetry Dock header when open**: when the telemetry panel is expanded, its header bar should not act as a collapse toggle; only the explicit collapse button minimizes it (keep clicking the collapsed bar to expand).
6. **Complete Admin editing & product illustrations**: make all editable product fields (including brand/manufacturer, SKU, category, tags, and category JSON specs in addition to name, price, warranty, color, stock) and customer fields (name, email, city, country, address, role, status, loyalty tier) editable in Admin; display live-updating product illustrations in the Admin product list and Product Editor drawer.
7. **Complete Admin cross-linking**: link customer names in product reviews (Product Editor drawer), order references in stock movements, product/order/category references in the Customer 360° event timeline, and categories in product tables.
8. **Exact Dashboard-to-detail numeric parity**: fix filter and aggregation mismatches so every clickable Dashboard KPI, chart bar, online badge, alert pill, and conversion funnel stage displays real un-truncated data matching its drill-down detail view identically (exclude cancelled orders consistently via `status=active`, use shared exact `[from_ms, to_ms)` windows, remove the 500-customer cap and `LIMIT 20000` truncation on `product_events`, align funnel and online drill-downs to unique customers with shared predicates, and display total revenue alongside order count in Admin Orders).
9. **Product links in Order Detail**: link every line item's product in Order Detail (opening the Product Editor drawer in Admin, or navigating to the Product Detail page in Storefront/My Orders).

## Outcome

All 9 demo-shop improvements were implemented in `crates/rizzdb-demo-shop` and `web/` (with rebuilt assets committed in `crates/rizzdb-demo-shop/assets/` and `crates/rizzdb-otel/assets/`), without touching any database engine crate (no engine bugs were discovered):

- **Monitoring timestamps & trace links**: `fmtTimeFull` in `web/src/lib/format.ts` now formats wall-clock times as `HH:MM:SS` without `.mmm`, preserving millisecond latency formatting (`fmtMs`); added `white-space: nowrap` to `.link-btn`, `.trace-link`, and the Monitoring Logs Timestamp/Service/Trace cells so trace links (`<id>… →`) stay on a single line.
- **Stable category counts**: Storefront category strip always displays static catalog totals; `compute_facets_native` / `format_facet_counts` in `crates/rizzdb-demo-shop/src/shop.rs` skip disjunctive `category_id` facet counting when scoped to a single category.
- **Add-to-cart toast**: `ShopAppRoot` renders an inline `"View cart"` action button in the add-to-cart toast that opens `CartDrawer`; removed conflicting legacy `.toast` / `.toast button` rules from `web/src/styles/shop.css`.
- **Telemetry Dock**: Removed the standalone `SQL` button and `.insp-sql-btn` styles; `#inspector-bar` is only clickable/interactive when collapsed, while expanded state collapses solely via `#btn-insp-collapse`.
- **Full Admin editing & illustrations**: Added `AdminProductUpdate` and `AdminUserUpdate` in `crates/rizzdb-demo-shop/src/admin.rs` (wired in `http.rs`) to edit all product fields (`sku`, `name`, `brand`, `category_id`, `price_cents`, `warranty_months`, `color`, `tags`, category JSON `specs`, and stock adjustments) and all customer fields (`name`, `email`, `city`, `country`, `address`, `role`, `status`, `loyalty_tier`). Added `<ProductIllustration size="mini" />` thumbnails to the Admin Products table and a live-updating `<ProductIllustration size="card" />` hero preview + technical specs editor to the Product Editor drawer, plus an `"Edit Profile"` tab in the Customer 360° drawer.
- **Cross-linking**: Linked product names in `OrderDetailModal` (opening Product Editor in Admin or `/p/:id` in Storefront/My Orders) and `CartDrawer`, reviewer names in Product Editor reviews (opening Customer 360°), `Order #` references in stock movements, entity links (`Order #`, `Product #`, `Category`) in Customer 360° event timelines, and category links in Admin product tables/headers.
- **Dashboard-to-detail numeric parity**: Unified `admin_dashboard`, `admin_list_orders`, and `admin_list_users` on exact half-open `[from_ms, to_ms)` windows, `status=active` (excluding `cancelled` orders consistently), `total_revenue_cents` in `/api/orders`, removal of `LIMIT 20000` and the hardcoded 500-user cap, and shared storefront session / funnel stage predicates (paginating matched user IDs in memory so SQL `IN (...)` stays bounded to `limit + 1`).
- **Verification**: Added `admin_dashboard_parity_full_editing_and_category_facets` in `crates/rizzdb-demo-shop/tests/admin_lifecycle.rs` (14/14 `rizzdb-demo-shop` tests pass), verified `(cd web && npm run check)`, and ran an interactive headless Playwright + Chrome walkthrough capturing and visually inspecting screenshots across all 9 items with zero console/page errors.


