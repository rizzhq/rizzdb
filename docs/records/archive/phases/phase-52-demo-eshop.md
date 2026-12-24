# Phase 52 — Demo E-shop (ISS-0024)

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), ISS-0024 ("Demo E-shop")

## Goal

Build a realistic, self-contained Demo E-shop (`crates/rizzdb-demo-shop`) powered by embedded
`rizzdb` + `rizzdb-events` and deployable to Google Cloud Run with scale-to-zero (`min-instances=0`,
`max-instances=1`, pre-seeded Docker image) so we can manually dogfood OLTP, OLAP, and cohort
analytics together and uncover real engine/SQL/API gaps.

## Work items

1. **Schema & Deterministic Seeder (`crates/rizzdb-demo-shop/src/seed.rs`):**
   - Tables: `categories`, `products` (with bitmap & ordered indexes on `category_id`, `brand`,
     `in_stock`, `price_cents`), `users`, `orders`, `order_items` (with `line_total_cents`), plus
     `EventStore` (`events`) for `signup`, `view`, `cart`, and `purchase` across 12 weekly buckets.
   - Configurable `--scale small|medium|large` (default `medium`: 10k products, 10k users,
     40k orders, ~100k order items, ~86.5k event marks) and `--seed-only` mode for Docker
     build-time pre-seeding.
2. **HTTP/1.1 API & Storefront/Analytics Logic (`src/shop.rs`, `src/http.rs`):**
   - Catalog search + faceted filtering (category, brand, price range, in-stock, sort, pagination)
     with live facet counts and per-query DB latency + SQL inspection.
   - Product detail (records `view` event), transactional checkout (`BEGIN` → stock check &
     decrement → `INSERT orders` + `order_items` → `COMMIT` + `purchase` event; HTTP 409 rollback
     on insufficient stock).
   - Analytics API: order KPIs, revenue by category, top 10 products, live conversion funnel
     (`signup → view → cart → purchase`), and `12×8` retention cohort matrix via `rizzdb-events`.
   - Read-only SQL playground (`POST /api/sql`, `SELECT` / `WITH` / `EXPLAIN` only).
3. **Web UI & Cloud Run Deployment (`src/ui.html`, `Dockerfile`, `docs/deploy-demo-shop.md`):**
   - Embedded single-page web UI (Storefront + Cart/Checkout + Analytics/Cohorts + SQL Playground
     + persistent SQL/Latency Inspector).
   - Multi-stage `Dockerfile` (pre-seeded DB, respects `$PORT`) + `.dockerignore` + Cloud Run
     deployment guide (`--min-instances=0 --max-instances=1`).

## Exit criteria

1. `rizzdb-demo-shop --seed-only --scale small` seeds, closes, and reopens cleanly with verified
   row counts and event counts.
2. End-to-end HTTP tests cover catalog filtering, facet counts, transactional checkout (including
   insufficient-stock rollback), SQL analytics, cohort/funnel, and SQL playground endpoints.
3. Multi-stage `Dockerfile` and Cloud Run deployment instructions ready (`$PORT` respected).
4. Workspace checks pass (`fmt`, both `clippy` commands with `-D warnings`,
   `cargo xtask check-disallowed`, `doc`, `rizzdb-demo-shop` tests).

## Outcome

Measured on release `target/bench-plain/release/rizzdb-demo-shop --scale medium` (`10k` products,
`10k` users, `40k` orders, `99,793` order items, `86,504` event marks, `16 MiB` on disk):

- Seed + 8 secondary indexes: **1.85 s** (cold reopen: **1.42 s**)
- Faceted `COUNT(*)` (`category_id = 1 AND in_stock = true`): **0.184 ms**
- Paginated sorted catalog page (`LIMIT 24`): **6.84 ms**; live category/brand facets: **5.4 ms**
- Orders KPI `GROUP BY status` (40k orders): **31.9 ms**
- Revenue by category (`JOIN` 100k `order_items` × `categories`): **217 ms**
- Top 10 products (`JOIN` 100k `order_items` × 10k `products`): **337 ms**
- Live conversion funnel (`rizzdb-events`): **0.75 ms**; `12×8` retention cohort: **1.36 ms**

Dogfooding findings logged in [docs/suggestions.md](../../suggestions.md):
- SQL aggregates currently require a bare column inside `SUM(col)` (not arithmetic like
  `SUM(qty * unit_price_cents)`).
- `CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS` would simplify idempotent startup.

All local checks passed (`cargo fmt --all --check`, both `cargo clippy` commands with `-D warnings`,
`cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc -p rizzdb-demo-shop --no-deps`,
`cargo nextest run -p rizzdb-demo-shop --profile ci`). Local checks only (hosted CI not yet observed).
