---
id: ISS-0152
title: "Use-case-driven 4-tab Admin redesign and extended e-shop time-series/customer/product APIs"
status: planned
priority: P1
depends: []
created: 2026-12-07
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
