---
id: ISS-0158
title: "Fix Minimum Rating filter, eliminate UI layout shifts, fix drawer scroll & close animation, move order actions to detail drawer, and link customer from order detail"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0158 — Fix Minimum Rating filter, eliminate UI layout shifts, fix drawer scroll & close animation, move order actions to detail drawer, and link customer from order detail

## Goal

1. Minimum Rating radio filter was broken (`FacetSidebar.tsx` read `r.min_tenths` while `/api/facets` returns `r.min`, and inputs lacked a shared `name`), causing all radios to check simultaneously without filtering.
2. Switching Monitoring tabs (`Overview`/`Traces`/`Logs`), Admin subtabs, or toggling Color swatches / facet chips caused horizontal and vertical layout shifts (`font-weight` jumps on `.active`/`.selected`, and `.facet-head` growing by 3px when `.facet-badge` appeared).
3. Admin Orders and My Orders tables duplicated inline action buttons that belong inside the Order Detail drawer; the Order Detail drawer also lacked a link to open the customer's 360° profile and posted admin transitions to the wrong `/status` path instead of `/transition`.
4. The Customer 360° Event Timeline drawer clipped instead of scrolling because `.event-timeline` had `overflow: hidden` with default `flex-shrink: 1` inside the flex `.admin-drawer-body`.
5. Right-hand drawers animated on open (`drawerSlideIn`) but snapped out immediately on close.

## Outcome

- Fixed Minimum Rating filter (`web/src/components/FacetSidebar.tsx`, `web/src/lib/types.ts`): reads `r.min ?? r.min_tenths`, groups radios with `name="min_rating"`, and supports clicking an active rating to toggle it off.
- Eliminated layout shifts (`web/src/styles/shop.css`, `web/src/styles/monitoring.css`): constant `font-weight` across inactive/active states for `.tab`, `.admin-subtab`, `.facet-chip`, `.swatch-btn`, `.rating-btn`, and `.quick-chip`; locked `.facet-head` / `.facet-head > span:first-child` height to `18px` (`min-height: 40px`) so `.facet-badge` toggles with 0.00px shift; suppressed mouse-click focus outlines via `:focus:not(:focus-visible)` while preserving keyboard `:focus-visible`.
- Added reusable animated `SlideDrawer` (`web/src/components/SlideDrawer.tsx`) with matching `drawerSlideOut` / `backdropFadeOut` exit transitions across Order Detail, Customer 360°, Product Editor, and Cart drawers.
- Fixed drawer scrolling in `web/src/styles/shop.css` (`max-height: 100dvh`, `min-height: 0`, `overscroll-behavior: contain`, `.admin-drawer-body > * { flex-shrink: 0; }`).
- Removed the `Actions` column from Admin Orders (`web/src/views/AdminView.tsx`) and My Orders (`web/src/views/OrdersView.tsx`); hosted both admin transitions (fixed to `POST /api/admin/orders/:id/transition`) and customer self-cancellation inside `OrderDetailModal.tsx`, and added a clickable customer link in the Order Detail header opening the Customer 360° drawer (`web/src/entries/shop.tsx`).
- Verified with automated Playwright pixel-level shift assertions (`<0.5px` on tabs & swatches), radio exclusivity/toggle-off, drawer scroll & `.is-closing` animation checks, and visual screenshot inspection with zero console/page errors.

