---
id: ISS-0157
title: "Unify Admin URL filter routing, add Dashboard drill-downs, and replace order weeks with dates"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0157 — Unify Admin URL filter routing, add Dashboard drill-downs, and replace order weeks with dates

## Goal

1. Admin tabs (`Dashboard`, `Products`, `Orders`, `Customers`) kept their filters in local component state instead of URL query parameters, so clicking Dashboard alerts (e.g., `orders waiting fulfillment`, `low-stock SKUs`) or reloading/sharing an Admin URL lost filters.
2. Dashboard widgets (`Revenue Trend`, `Top Categories`, `Storefront Conversion Funnel`, KPI cards, `online now` badge) were static instead of drilling down into pre-filtered Admin sections.
3. Customer order lists and the Order Detail drawer displayed opaque internal week numbers (`W11`) instead of human-readable timestamps (`created_at_ms`).

## Outcome

- Unified Admin URL router (`web/src/lib/url.ts`, `web/src/entries/shop.tsx`, `web/src/views/AdminView.tsx`):
  - `AdminQueryState`, `parseAdminQuery`, and `buildAdminUrl` serialize all Admin filters (`window`, `q`, `category`, `stock`, `status`, `role`, `online`, `event`, `from_ms`, `to_ms`, `page`) consistently into `/admin`, `/admin/products`, `/admin/orders`, and `/admin/customers` with `popstate` support.
- Backend drill-down support (`crates/rizzdb-demo-shop/src/admin.rs`, `src/http.rs`, `src/shop.rs`):
  - `GET /api/admin/dashboard` now returns `window_start_ms` and `bucket_ms`.
  - `GET /api/admin/orders` accepts comma-separated multi-status filters (`status=paid,packed`) and time range bounds (`from_ms`, `to_ms`).
  - `GET /api/admin/users` accepts `online=1`, `event=<funnel_stage>`, and `from_ms` (filtering against `product_events` via `idx_prod_events_time`).
  - `GET /api/orders` and `GET /api/orders/:id` include `created_at_ms`.
- Interactive Dashboard drill-downs & order dates (`web/src/views/AdminView.tsx`, `OrdersView.tsx`, `OrderDetailModal.tsx`, `web/src/styles/shop.css`):
  - Alert pills, KPI cards, `online now` badge, `Revenue Trend` chart bars, `Top Categories` rows, and `Storefront Conversion Funnel` rows all navigate with pre-populated URL filters and show dismissible filter chips (`Awaiting Fulfillment`, `Period`, `Online Now`, `Funnel`).
  - Replaced `Week` with formatted `Date` / `Placed <date>` across `My Orders` and the Order Detail drawer, and fixed `lifetime_spend_cents` rendering in the Admin Customer Directory.
- Verified with integration tests (`crates/rizzdb-demo-shop/tests/admin_lifecycle.rs`), `npm --prefix web run check`, `node --check`, and an end-to-end Playwright headless Chrome walkthrough across desktop and mobile with zero console/page errors.

