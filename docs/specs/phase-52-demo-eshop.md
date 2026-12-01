# Phase 52 — Demo E-shop (`#24`)

- **Status:** In progress (2026-12-01)
- **Roadmap item:** [docs/roadmap.md](../roadmap.md), `#24` ("Demo E-shop")

## Goal

Build a realistic, self-contained Demo E-shop (`crates/rizzdb-demo-shop`) powered by embedded
`rizzdb` + `rizzdb-events` and deployable to Google Cloud Run with scale-to-zero (`min-instances=0`,
`max-instances=1`, pre-seeded Docker image) so we can manually dogfood OLTP, OLAP, and cohort
analytics together and uncover real engine/SQL/API gaps.

## Work items

1. **Schema & Deterministic Seeder (`crates/rizzdb-demo-shop`):**
   - Tables: `categories`, `products` (with bitmap & ordered indexes on `category_id`, `brand`,
     `in_stock`, `price_cents`), `users`, `orders`, `order_items`, plus `EventStore` (`events`)
     for `view`, `cart`, and `purchase` across 12 weekly buckets.
   - Configurable `--scale small|medium|large` (default `medium`: 10k products, 10k users,
     50k orders, ~125k order items, ~150k events) and `--seed-only` mode for Docker build-time
     pre-seeding.
2. **HTTP/1.1 API & Storefront/Analytics Logic:**
   - Catalog search + faceted filtering (category, brand, price range, in-stock, sort, pagination)
     with live facet counts and per-query DB latency + SQL inspection.
   - Product detail (records `view` event), transactional checkout (`BEGIN` → stock check &
     decrement → `INSERT orders` + `order_items` → `COMMIT` + `purchase` event).
   - Analytics API: revenue by category, top products, order stats, live conversion funnel
     (`view → cart → purchase`), and `12×8` retention cohort matrix via `rizzdb-events`.
3. **Web UI & Cloud Run Deployment:**
   - Embedded single-page web UI (Storefront + Cart/Checkout + Analytics/Cohorts + SQL/Latency
     Inspector).
   - Multi-stage `Dockerfile` (pre-seeded DB, respects `$PORT`) and Cloud Run deployment guide.

## Exit criteria

1. `rizzdb-demo-shop --seed-only --scale small` seeds, closes, and reopens cleanly with verified
   row counts and event counts.
2. End-to-end HTTP tests cover catalog filtering, facet counts, transactional checkout (including
   insufficient-stock rollback), SQL analytics, and cohort/funnel endpoints.
3. Multi-stage `Dockerfile` builds and serves cleanly on `$PORT`.
4. Workspace checks pass (`fmt`, both `clippy` commands with `-D warnings`,
   `cargo xtask check-disallowed`, `doc`, `rizzdb-demo-shop` tests).
