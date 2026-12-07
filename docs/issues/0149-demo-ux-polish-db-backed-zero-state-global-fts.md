---
id: ISS-0149
title: "Demo UX polish: DB-backed zero-state global FTS suggest, auto demo account, clean category reset, and Admin pagination"
status: done
priority: P1
milestone: MS-0017
depends: [ISS-0147]
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0149 — Demo UX polish: DB-backed zero-state global FTS suggest, auto demo account, clean category reset, and Admin pagination

## Goal

1. **Global FTS typeahead + DB-backed zero-state:** Fix HTML-entity corruption in
   `highlightMatch` (`&amp;` split by `<mark>`), fix false `Filter by Spec` matches triggered
   solely by category name, search across the entire catalog instead of scoping to the current
   category, include `sku` in `idx_products_fts`, and serve zero-state suggestions on search
   focus directly from RizzDB (popular searches from `product_events`, categories, top-rated
   products — no hard-coded suggestions).
2. **Automatic demo customer session:** Remove manual `Customer ID` inputs in Orders and Cart;
   select an existing customer from RizzDB once per browser session (persisted in
   `localStorage`) and display their name cleanly.
3. **Clean category switching & consistent category counts:** Switching categories resets
   active filters cleanly and category counts remain consistent without dropping shared filters.
4. **Admin pagination:** Add standard SQL `LIMIT` / `OFFSET` pagination (`page`, `limit`,
   `total`, `Prev / Next`) across Admin `Orders`, `Inventory`, `Logistics`, `Users`, and
   `Reviews`, powered directly by the engine PK lookup join from ISS-0147.

## Outcome

- Added `sku` to `idx_products_fts` in `crates/rizzdb-demo-shop/src/seed.rs`.
- Upgraded `ShopApp::suggest()` in `crates/rizzdb-demo-shop/src/shop.rs` to serve 100% DB-backed
  zero-state suggestions (popular searches from `product_events`, live bitmap category counts,
  and top-rated in-stock products), search globally across all categories, and require direct
  spec label/value token matches for `Filter by Spec`.
- Added `GET /api/session/customer` (`ShopApp::session_customer`) to resolve a real demo
  customer from RizzDB once per session, removed manual `Customer ID` inputs from Cart and
  Orders, and fixed HTML-entity splitting in `highlightMatch`.
- Reset filters cleanly when switching categories in the category strip.
- Added standard SQL `COUNT(*)` + `LIMIT` / `OFFSET` pagination (`page`, `limit`, `total`,
  `total_pages`) across Admin Orders, Inventory (SKU stock & movements), Logistics, Users, and
  Reviews, verified with integration tests in `crates/rizzdb-demo-shop/tests/admin_lifecycle.rs`.

