---
id: ISS-0161
title: "Replace OFFSET pagination with keyset cursor pagination across demo shop APIs and Admin UI"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0161 — Replace OFFSET pagination with keyset cursor pagination across demo shop APIs and Admin UI

## Goal

All six operational management list endpoints in `crates/rizzdb-demo-shop/src/admin.rs` (`admin_list_products`, `admin_list_orders`, `admin_list_users`, `admin_inventory`, `admin_list_shipments`, `admin_list_reviews`) previously used `LIMIT N OFFSET (page - 1) * N`, which scans and discards O(offset) rows on deep pages and drifts when rows are inserted or updated concurrently.

When this issue closes:
- Zero `OFFSET` clauses remain in `crates/rizzdb-demo-shop/src/admin.rs`.
- Every management list endpoint accepts `?after=<cursor>` and `?before=<cursor>` (plus `mov_after` / `mov_before` on `/api/inventory`) and executes `LIMIT (lim + 1)` keyset seeks:
  - Single-column PK cursors (`"{id}"`) on `orders` (`o.id DESC`), `customers` (`u.id ASC`), `products` (`id ASC`), `shipments` (`s.id DESC`), `reviews` (`r.id DESC`), and `inventory_movements` (`m.id DESC`).
  - Composite `(stock, id)` cursors (`"{stock}_{id}"`) on low/out-of-stock `products` and `/api/inventory` (`(stock > s OR (stock = s AND id > id)) ORDER BY stock ASC, id ASC`, reversed for `before`).
  - Bounded FTS rank cursors (`"r_{idx}"`) on FTS product search.
- Uniform cursor response contract (`limit`, `total`, `has_more`, `has_prev`, `next_cursor`, `prev_cursor`) across all endpoints.
- Admin UI URL router (`web/src/lib/url.ts`), `Pagination.tsx` (`⇤ First`, `← Prev`, `Next →`), and `AdminView.tsx` navigate via `?after=` / `?before=` cursors and clear cursors whenever filters change.
- Storefront `GET /api/products?page=N&limit=24` remains untouched so `scripts/demo-measure.py` stays compatible.

## Outcome

- Added keyset cursor helpers (`CursorMode`, `parse_i64_cursor`, `parse_stock_id_cursor`, `parse_rank_cursor`, `cursor_row_order`) in `crates/rizzdb-demo-shop/src/admin.rs` and converted all six management list methods (`admin_list_users`, `admin_list_orders`, `admin_inventory`, `admin_list_shipments`, `admin_list_reviews`, `admin_list_products`) from `OFFSET` to `LIMIT (lim + 1)` keyset pagination.
- Updated `crates/rizzdb-demo-shop/src/http.rs` to forward `after` / `before` (and `mov_after` / `mov_before` on `/api/inventory`).
- Updated `web/src/lib/url.ts`, `web/src/components/Pagination.tsx`, and `web/src/views/AdminView.tsx` to store `?after=` / `?before=` in the URL, reset cursors on filter changes, and render `⇤ First`, `← Prev`, `Next →` controls.
- Verified with `npm --prefix web run check`, `node --check`, `cargo nextest run -p rizzdb-demo-shop -p rizzdb-otel` (16/16 passed, including forward/backward/round-trip keyset tests across all 8 endpoint variants including composite `(stock, id)` and FTS rank cursors), `cargo clippy --all-targets -- -D warnings`, and headless Playwright walkthrough + visual screenshot inspection (0 `/api/admin/*` calls, 0 console/page/HTTP errors).
