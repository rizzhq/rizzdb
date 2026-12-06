---
id: ISS-0131
title: "Complete e-shop administration, order lifecycle, inventory, logistics, and reviews"
status: done
priority: P1
milestone: MS-0013
depends: []
created: 2026-12-06
closed: 2026-12-06
---

# ISS-0131 — Complete e-shop administration, order lifecycle, inventory, logistics, and reviews

## Goal

Extend `rizzdb-demo-shop` into a complete e-shop application covering both customer storefront
and operations administration — users & roles, persistent cart, full order lifecycle with
atomic inventory reservation and release on cancel/return, multi-warehouse inventory ledger,
carrier shipment tracking synchronized with order status, product reviews with moderation and
live rating recalculation, and a zero-ETL admin HTAP overview dashboard.

## Design & Implementation

1. **Extended Schema & Idempotent Seeding (`crates/rizzdb-demo-shop/src/seed.rs`):**
   - Added 7 operational tables (`user_profiles`, `warehouses`, `inventory_movements`,
     `shipments`, `order_events`, `reviews`, `cart_items`) with `CREATE TABLE IF NOT EXISTS`
     and matching ordered/bitmap secondary indexes (`idx_products_stock`,
     `idx_user_profiles_role`, `idx_inv_mov_product`, `idx_inv_mov_wh`, `idx_shipments_order`,
     `idx_shipments_status`, `idx_order_events_order`, `idx_reviews_product`,
     `idx_reviews_status`, `idx_cart_items_user`).
   - Added `ensure_extended_seed(db)` so both fresh seeds and upgraded persisted images
     deterministically populate 3 European hubs (`PRG-1`, `BER-1`, `VIE-1`), user roles/tiers,
     initial stock movements, shipments, order audit timelines, and product reviews.
2. **Operational & Administration Backend (`crates/rizzdb-demo-shop/src/admin.rs`, `shop.rs`, `http.rs`):**
   - **Checkout & Cart:** `checkout()` now atomically records `inventory_movements` (`-qty`),
     initial `order_events` (`pending -> paid`), and clears persisted `cart_items` inside the
     same ACID transaction. Added `GET /api/cart`, `POST /api/cart/items`,
     `DELETE /api/cart/items/:product_id`.
   - **Order Lifecycle:** `GET /api/orders/:id` (line items + shipment + audit timeline),
     `POST /api/orders/:id/cancel` (customer self-cancellation restoring stock), and
     `POST /api/admin/orders/:id/transition` enforcing the state machine
     (`pending -> paid -> packed -> shipped -> delivered -> returned`, plus `cancelled`),
     automatically creating/syncing shipments and restoring `products.stock` + logging
     `inventory_movements` on cancel/return.
   - **Inventory, Logistics, Users, Reviews & HTAP Overview:** Implemented
     `/api/admin/overview`, `/api/admin/users`, `/api/admin/users/:id/update`,
     `/api/admin/orders`, `/api/admin/inventory`, `/api/admin/inventory/adjust` (with negative
     stock rejection), `/api/admin/shipments`, `/api/admin/shipments/:id/status` (syncing
     parent order status + timeline), `/api/products/:id/reviews` (`GET`/`POST` with verified
     purchase check and atomic `products.rating_tenths` recompute), `/api/admin/reviews`, and
     `/api/admin/reviews/:id/moderate`.
3. **Storefront Reviews & 6-Tab Admin UI (`crates/rizzdb-demo-shop/assets/{index.html,styles.css,app.js}`):**
   - Added Customer Reviews rating summary, histogram, verified purchase badges, and live
     "Write a Review" form on `/p/:id`.
   - Added Order Details modal (line items, shipment tracking, audit timeline) and self-cancel
     action on `/orders`.
   - Added **Admin** nav tab (`/admin`) with 6 sub-tabs: `Overview` (live HTAP KPIs, warehouse
     hubs, lifecycle distribution, carrier throughput, low-stock quick restock), `Orders`,
     `Inventory`, `Logistics`, `Users`, and `Reviews`.

## Outcome

- `cargo test -p rizzdb-demo-shop --test admin_lifecycle`: passes end-to-end across all admin
  and storefront operational endpoints, including exact inventory conservation under 10
  concurrent threads racing on a hot SKU (`committed + final_stock == 5`, zero oversells).
- `node --check crates/rizzdb-demo-shop/assets/app.js`: passes.
- Headless Playwright + Chrome interactive walkthrough across `/p/1` review submission, Order
  Detail modal, and all 6 Admin sub-tabs (including live stock adjustment): `0` console errors,
  `0` page errors, all 8 screenshots visually inspected.
