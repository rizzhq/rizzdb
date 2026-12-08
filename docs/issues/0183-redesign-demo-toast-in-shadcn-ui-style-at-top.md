---
id: ISS-0183
title: "Redesign demo toast in shadcn/ui style at top-center to avoid panel collisions"
status: done
priority: P2
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-0183 — Redesign demo toast in shadcn/ui style at top-center to avoid panel collisions

## Goal

The dark bottom-right toast (`bottom: 58px; right: 22px`) collided with the expanded Telemetry Dock's trace rows and overlapped the bottom action area (`Place Order` / confirmation banner) of the right-side Cart Drawer. Redesign the toast in clean shadcn/ui style (light bordered card with status icon, action button, and dismiss button) positioned at top-center (`top: 68px; left: 50%`) so it stays clear of the Telemetry Dock and right-side drawers.

## Outcome

- Updated `web/src/entries/shop.tsx` to render a shadcn/ui-styled toast inside `.toast-viewport` with a success/error status icon, crisp message, dark action pill (`View cart` on add-to-cart, `View order` on checkout), and explicit `×` dismiss button.
- Updated `web/src/styles/shop.css` to position `.toast-viewport` centered below the topbar (`top: 68px; left: 50%; transform: translateX(-50%)`) with clean white surface, `#e2e8f0` border, layered shadow, error state styling, and slide-down entrance animation.
- Rebuilt frontend assets via `(cd web && npm run check)` into `crates/rizzdb-demo-shop/assets/` and verified in headless Playwright + Chrome across all three scenarios (Storefront with expanded Telemetry Dock, Cart Drawer checkout + `View order`, and Admin Product Editor save + dismiss) with visual screenshot inspection, zero overlap, and zero console/page errors.

