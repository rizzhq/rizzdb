---
id: ISS-0133
title: "Unify header across Store/Admin/Monitoring, live telemetry dock, Product Analytics, and UX polish"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0133 — Unify header across Store/Admin/Monitoring, live telemetry dock, Product Analytics, and UX polish

## Goal

1. Unify the top navigation across all three primary sections (`Store`, `Admin`, `Monitoring`) so the topbar height, light chrome, and right-aligned 3-section switcher align pixel-for-pixel everywhere, while moving `Product Analytics` and `SQL` into contextual `Admin` sub-tabs and keeping customer `Orders` next to `Cart` in the storefront.
2. Replace the local-only Engine Log footer with a Live Telemetry Dock backed by embedded Monitoring (`/api/otel/overview`, `/api/otel/traces`, `/api/otel/logs`): collapsed state is a clean full-bar click-to-expand summary with no action buttons; expanded state removes `Clear`, uses icon buttons (open Monitoring, expand/compact height, collapse), shows live Monitoring traces/logs + latency/error pills, and deep-links every trace/log straight into `/monitoring?tab=traces&trace=<id>`.
3. Track real end-to-end e-shop user journey events into column-primary `product_events` inside RizzDB (`page_view`, `category_select`, `filter_apply`, `search`, `sort_change`, `product_view`, `add_to_cart`, `cart_open`, `purchase`, `order_packed`/`order_shipped`/`order_delivered`/`order_cancelled`/`order_returned`, `review_submit`) and expose a live Product Analytics dashboard inside Admin.
4. Audit and polish storefront UX: eliminate filter sidebar horizontal overflow, collapse long Brand/facet lists to top 5 + `Show all (N)` toggle, add 1-click quick-filter pills (`In Stock`, `4.5★ & up`, budget cap), add an active filter count badge, align product card heights/footers, and add `✓ Added` feedback on `+ Add`.

## Outcome

- **Unified Header (`Store · Admin · Monitoring`):** Updated `crates/rizzdb-demo-shop/assets/{index.html,styles.css,app.js}` and `crates/rizzdb-otel/assets/{index.html,styles.css,app.js}` to share an identical `60px` light frosted topbar (`max-width: 1420px`, `scrollbar-gutter: stable`) and right-side segmented 3-section switcher (`Store | Admin | Monitoring`). Moved `Product Analytics` and `SQL` into the contextual Admin sub-bar (`Overview | Product Analytics | Orders | Inventory | Logistics | Users | Reviews | SQL`) while preserving `/analytics` and `/sql` routes; kept customer `Orders` next to `Cart` in Store.
- **Monitoring-Backed Live Telemetry Dock:** Rebuilt the bottom bar to poll and stream live `/api/otel/overview`, `/api/otel/traces`, and `/api/otel/logs` with `Traces` and `Logs` tabs and compact `p50`/`p95`/`DB`/`err%` pills. Collapsed state has zero buttons and opens on clicking anywhere along the bar; expanded state uses icon-only controls (`Open Monitoring`, height toggle, collapse) with no `Clear` button, and every trace/log entry deep-links directly into `/monitoring?tab=traces&trace=<id>` (with `/monitoring` pre-selecting the trace waterfall on load).
- **Product Journey Analytics in RizzDB:** Added column-primary `product_events` table with secondary indexes and idempotent seed in `crates/rizzdb-demo-shop/src/seed.rs`, backend ingestion & zero-ETL analytics (`POST /api/events/track`, `GET /api/admin/product-analytics`) in `crates/rizzdb-demo-shop/src/{admin.rs,shop.rs,http.rs}` (automatically recording `purchase`, fulfillment transitions, and `review_submit`), frontend journey tracking in `app.js`, and a full Product Analytics view (7-stage Journey Funnel, Top Filters/Sorts/Searches, Live User Event Stream, Revenue by Category, Top 10 Products, and 12×8 Cohort) plus a `Product Journey Funnel` SQL preset.
- **Storefront UX Polish & Browser Verification:** Fixed sidebar `overflow-x` (`274/274` px across Home & Laptops), collapsed Brand & long checkbox facets to top 5 + `Show all (N)`, added 1-click quick filters and active filter badge, aligned product card titles/footers, and added `✓ Added` feedback. Verified via `node --check`, `admin_lifecycle` integration tests, and a headless Chrome Playwright walkthrough capturing and visually inspecting screenshots of Store, Laptops + expanded Live Telemetry Dock (`Traces` and `Logs`), Admin Product Analytics, Admin SQL Playground, and Monitoring deep-link with 0 console/page errors and 0 px header drift across all 3 sections.
