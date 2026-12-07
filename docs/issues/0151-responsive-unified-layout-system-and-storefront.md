---
id: ISS-0151
title: "Responsive unified layout system and Storefront/Product Detail UX polish"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0151 — Responsive unified layout system and Storefront/Product Detail UX polish

## Goal

- Visual audit across `1920×1080` desktop and `390×844` mobile exposed inconsistent layout
  containers (`<main class="shell">` missing `.main-shell` max-width/padding so Storefront and
  Product Detail stretch edge-to-edge at 1920px), clipped mobile headers (`Cart` cut off on
  Storefront, `RizzShop` clipped to `RizzSho` with `+46px` horizontal overflow on Monitoring,
  Admin tabs clipped behind `Refresh`), misaligned Product Detail review rows, Telemetry Dock
  icon overlap, and a `.toFixed()` runtime error on partial data.
- When closed: Store, Admin, and Monitoring share one consistent centered container (`1380px`,
  `1120px` on Product Detail) with generous responsive padding, zero horizontal overflow at both
  `1920px` and `390px`, compact non-clipping mobile headers, clean Product Detail & review card
  alignment, uncluttered Telemetry Dock spacing, and zero console/page errors verified via
  Playwright screenshots at desktop and mobile viewports.

## Outcome

- Fixed `<main class="main-shell">` in `web/src/entries/shop.tsx` and unified container max-width
  (`1380px`, `1120px` for Product Detail) and responsive outer padding (`24px` desktop / `14px`
  mobile) across `web/src/styles/shop.css` and `web/src/styles/monitoring.css`.
- Redesigned mobile topbar (`<= 640px` / `<= 720px`) using `display: contents` on `.top-nav` so
  Brand + `Store | Admin | Monitoring` share Row 1 identically across all 3 apps and Storefront
  Search + `My Orders` + `Cart` fit cleanly on Row 2 (`headerH` reduced from `203px`/`178px` to
  `136px`/`94px`, zero clipping).
- Fixed Product Detail review header alignment (`.review-head-main` left, `Verified Purchase`
  right), Telemetry Dock `.inspector-actions` / `.insp-icon-btn` spacing, and guarded `.toFixed()`
  calls in `TelemetryDock.tsx`, `ProductDetailView.tsx`, and `AdminView.tsx`.
- Verified via headless Chromium Playwright across `1920×1080` and `390×844` on Store, Product
  Detail, Admin, and Monitoring: all 4 desktop views aligned at `mainW: 1380`, `overflowX <= 0`
  everywhere (down from `+46px` on mobile Monitoring), and `0` console/page errors.

