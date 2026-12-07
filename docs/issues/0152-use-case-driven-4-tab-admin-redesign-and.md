---
id: ISS-0152
title: "Use-case-driven 4-tab Admin redesign and extended e-shop time-series/customer/product APIs"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0152 — Use-case-driven 4-tab Admin redesign and extended e-shop time-series/customer/product APIs

## Goal

- Admin currently scatters 8 overlapping tabs (`Overview`, `Product Analytics`, `Orders`,
  `Inventory`, `Logistics`, `Users`, `Reviews`, `SQL`), lacks real time-windowed revenue/sales
  analytics (`orders` has no `created_at_ms`), cannot search & edit a product, cannot inspect a
  customer's full order history or behavioral `product_events` timeline, cannot show live online
  sessions, and displays `$0` revenue in Product Analytics.
- When closed:
  - `orders` includes `created_at_ms` (seeded realistically over the last 90 days up to now).
  - Admin is streamlined to 4 focused business tabs: **Dashboard** (`24h | 7d | 30d` revenue,
    orders, AOV with period-over-period % delta, live online sessions from `product_events`,
    daily/hourly revenue chart, top selling categories & products, and storefront funnel),
    **Products** (FTS/SKU search, category/stock filters, and full Product Editor drawer for
    name/price/warranty/color/ACID stock adjustments + 7d/30d sales + product review moderation),
    **Orders** (merged with Logistics tracking & lifecycle transitions + search), and
    **Customers** (search + 360° Customer Detail drawer with full order history & `product_events`
    timeline).
  - All views are backed by real RizzDB queries and verified on desktop and mobile via Playwright.

## Outcome

- Extended e-shop data model & indexes in `crates/rizzdb-demo-shop/src/seed.rs` and `shop.rs`:
  - Added `orders.created_at_ms` seeded across the last 90 days (plus live checkout timestamps)
    with ordered indexes `idx_orders_created_at`, `idx_items_product`, and `idx_prod_events_user`.
  - Enriched `product_events` seeding across 7 days with active sessions in the last 3 minutes
    linked to real customer IDs.
- Added use-case-driven Admin APIs in `crates/rizzdb-demo-shop/src/admin.rs` and `http.rs`:
  - `GET /api/admin/dashboard?window=24h|7d|30d` (revenue/orders/AOV with period-over-period %
    delta, bucketed revenue comparison series, top categories, top products, storefront funnel,
    live online sessions in last 5m, and operational alerts).
  - `GET /api/admin/products` (lazy FTS/SKU search, category & stock filters, pagination),
    `GET /api/admin/products/:id` (7d/30d sales, stock movements, reviews), and
    `POST /api/admin/products/:id` (ACID catalog edit + inventory ledger adjustment).
  - `GET /api/admin/customers/:id` (360° profile, lifetime stats, itemized order history, and
    chronological `product_events` timeline) and search (`q`) + timestamps on `GET /api/admin/orders`.
- Streamlined Admin UI in `web/src/views/AdminView.tsx` to 4 focused tabs (`Dashboard`, `Products`,
  `Orders`, `Customers`) with slide-over Product Editor and Customer 360° drawers.
- Verified via `cargo clippy`, `cargo nextest run -p rizzdb-demo-shop --profile ci` (13/13 passed),
  and Playwright walkthroughs at `1920×1080` and `390×844` (0 console errors, 0 mobile overflow).

