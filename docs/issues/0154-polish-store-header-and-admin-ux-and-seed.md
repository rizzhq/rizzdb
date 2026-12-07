---
id: ISS-0154
title: "Polish Store, Header, and Admin UX and seed realistic customer names and order events"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0154 — Polish Store, Header, and Admin UX and seed realistic customer names and order events

## Goal

- Post-deploy user walkthrough on `demo.rizzdb.com` identified concrete Store, Header, Admin, and
  seed-data UX issues:
  - Primary section tabs (`Store | Admin | Monitoring`) shifted horizontally when switching out of
    Store because `My Orders` + `Cart` rendered to their right; empty Cart displayed `0`; manual
    `Refresh` buttons appeared across Admin and Orders.
  - Filter sidebar header (`Filters` / `Reset`) clipped into rounded borders and tall facet lists
    clipped at the bottom without scrolling; quick filter chips sat flush against product cards;
    product cards showed a blank square instead of category SVG illustrations; select chevrons sat
    flush against borders.
  - Customer-facing storefront UI exposed DB jargon (`Checkout (ACID Transaction)`, `ACID stock
    reservation`); order status filters/pills were lowercase; Order Detail opened in a center modal
    instead of a slide-over drawer; order state transitions fired in one click without icons or
    confirmation; drawers lacked slide transitions.
  - Seeded customers used synthetic `Customer #N` names, and customers with orders showed
    `Event Timeline (0)` because `product_events` were only seeded for users `1..=60`.

## Outcome

- Pinned `.section-switcher` to the far right in `web/src/components/AppHeader.tsx`, hid the cart
  count badge when empty (`cartCount === 0`), and removed manual `Refresh` buttons from Admin and
  Orders (`web/src/entries/shop.tsx`, `web/src/views/OrdersView.tsx`).
- Restored crisp color-tinted category SVG illustrations in `web/src/components/ProductIllustration.tsx`
  and wired them into `StoreView.tsx` and `ProductDetailView.tsx`.
- Fixed `.sidebar-top` padding, made `.sidebar-facets` vertically scrollable, added breathing room
  below `.quick-filters` and `.active-chips`, styled all `<select>` elements with clean custom SVG
  chevrons (`right 11px center`, `padding-right: 34px`), and added smooth slide-in transitions to
  all drawers in `web/src/styles/shop.css`.
- Capitalized all status badges, filter pills, loyalty tiers, and audit transitions via `fmtStatus`
  (`web/src/lib/format.ts`, `StatusBadge.tsx`), converted `OrderDetailModal.tsx` into a right-hand
  slide-over drawer consistent with Customer/Product drawers, created `OrderActions.tsx` with SVG
  icons and inline confirmation, and removed unnecessary DB jargon from storefront UI.
- Updated `crates/rizzdb-demo-shop/src/seed.rs` to seed realistic customer names and emit matching
  `product_view` → `add_to_cart` → `purchase` rows in `product_events` for every seeded order, and
  ensured monotonic funnel counts in `crates/rizzdb-demo-shop/src/admin.rs`.
- Verified with `npm --prefix web run check` and `cargo nextest run -p rizzdb-demo-shop` (13/13
  passed).

