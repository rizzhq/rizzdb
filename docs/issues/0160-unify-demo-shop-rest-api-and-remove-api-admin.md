---
id: ISS-0160
title: "Unify Demo Shop REST API and remove /api/admin namespace"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0160 — Unify Demo Shop REST API and remove /api/admin namespace

## Goal

The Demo E-shop previously exposed a parallel `/api/admin/*` route namespace alongside `/api/*` for the same domain resources (`/api/products` vs `/api/admin/products`, `/api/orders` vs `/api/admin/orders`, `/api/admin/users`, `/api/admin/dashboard`, etc.), plus RPC-style `POST .../update` mutations and duplicate `ShopApp::list_orders` code.

When this issue closes:
- All Demo E-shop endpoints use a single resource-oriented REST surface under `/api/*` with standard HTTP verbs (`GET`, `POST`, `PATCH`, `DELETE`):
  - `GET /api/products` (storefront faceted search by default; `?view=table` or `?stock=low|out` returns the management table), `GET /api/products/:id` (PDP by default; `?view=manage` returns management detail), `PATCH /api/products/:id`
  - `GET /api/orders` (unified for both customer `?user_id=N` and pipeline filters `?status=`, `?q=`, `?from_ms=`, `?to_ms=`), `GET /api/orders/:id`, `POST /api/orders/:id/transition`, `POST /api/orders/:id/cancel`
  - `GET /api/customers` (returning `"customers"`), `GET /api/customers/:id`, `PATCH /api/customers/:id`
  - `GET /api/dashboard`, `GET /api/inventory`, `POST /api/inventory/adjust`, `GET /api/shipments`, `POST /api/shipments/:id/status`, `GET /api/reviews`, `POST /api/reviews/:id/moderate`, `GET /api/analytics/overview`, `GET /api/analytics/products`
- Legacy `/api/admin/*` routes are completely removed (return `404`), with no compatibility shims.
- Frontend (`AdminView`, `OrderDetailModal`, `MonitoringApp` trace filter chips) and integration tests use the unified `/api/*` endpoints.

## Outcome

- Unified HTTP routing in `crates/rizzdb-demo-shop/src/http.rs`, removing all `/api/admin/*` routes and switching product and customer updates to `PATCH /api/products/:id` and `PATCH /api/customers/:id`.
- Removed duplicate `ShopApp::list_orders` in `crates/rizzdb-demo-shop/src/shop.rs` and updated `admin_list_users` in `crates/rizzdb-demo-shop/src/admin.rs` to return `"customers"`.
- Updated `web/src/views/AdminView.tsx`, `web/src/components/OrderDetailModal.tsx`, `web/src/views/MonitoringApp.tsx`, rebuilt assets (`npm --prefix web run check`), and updated `crates/rizzdb-demo-shop/tests/admin_lifecycle.rs` (including asserting `404` for `/api/admin/dashboard` and `/api/admin/products`).
- Verified with `npm --prefix web run check`, `node --check`, `cargo nextest run -p rizzdb-demo-shop -p rizzdb-otel` (16/16 passed), and `cargo clippy -p rizzdb-demo-shop -p rizzdb-otel --all-targets -- -D warnings`.
