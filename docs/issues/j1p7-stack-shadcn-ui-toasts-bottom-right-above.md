---
id: ISS-j1p7
title: "Stack shadcn/ui toasts bottom-right above telemetry dock with slide-from-right animation"
status: done
priority: P2
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-j1p7 — Stack shadcn/ui toasts bottom-right above telemetry dock with slide-from-right animation

## Goal

Move the shadcn/ui toast stack back to the standard bottom-right corner, automatically elevated above the Telemetry Dock (`calc(var(--insp-height) + 16px)` when open/expanded/resized, `56px` when collapsed), sliding in from the right, supporting multiple stacked toasts concurrently (e.g. adding several products to cart), and closing the Cart Drawer on checkout success so the checkout confirmation toast never collides with `Place Order`.

## Outcome

- Updated `web/src/entries/shop.tsx` to maintain a stack of up to 4 concurrent toasts (`toasts` state + per-toast `toastTimersRef` map + `dismissToast`), close `CartDrawer` cleanly on `onCheckoutSuccess`, and wire individual action/dismiss handlers per toast.
- Updated `web/src/styles/shop.css` to dock `.toast-viewport` at bottom-right above `--insp-height` (`body.insp-collapsed .toast-viewport { bottom: 56px; }`), slide toasts in from the right (`toastSlideIn`), and give stacked cards a uniform `410px` width matching shadcn/ui Sonner.
- Rebuilt frontend assets via `(cd web && npm run check)` into `crates/rizzdb-demo-shop/assets/` and verified in headless Playwright + Chrome across 3-item multi-toast stacking, collapsed vs. expanded Telemetry Dock elevation, and checkout drawer close + `View order` toast with visual screenshot inspection and zero console/page errors.

