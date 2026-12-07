---
id: ISS-0150
title: "Migrate Store, Admin, and Monitoring frontend to shared Preact + TypeScript + Vite"
status: done
priority: P1
milestone: MS-0017
depends: [ISS-0148, ISS-0149]
created: 2026-12-07
closed: 2026-12-07
adrs: [ADR-0048]
---

# ISS-0150 — Migrate Store, Admin, and Monitoring frontend to shared Preact + TypeScript + Vite

## Goal

The vanilla `innerHTML` frontend has grown beyond 3,300 lines across `rizzdb-demo-shop/assets`
and `rizzdb-otel/assets` with duplicated topbar markup/CSS and manual DOM event re-binding.
Migrate Store, Admin, and Monitoring (both embedded and standalone) into a shared Preact +
TypeScript + Vite workspace (`web/`) with reusable typed components (`AppHeader`,
`TelemetryDock`, `Pagination`, `DataTable`, `SearchBox`, `FacetSidebar`, `MonitoringApp`),
compiled into static assets embedded by Rust, wired into CI and Docker builds, and verified
end-to-end with Playwright + headless Chrome.

## Outcome

- Created `web/` workspace (`package.json`, `tsconfig.json`, `build.mjs`) using Preact + strict
  TypeScript + Vite (15 npm packages, ~1.3s full dual-bundle build).
- Built shared typed components in `web/src/components/` (`AppHeader`, `TelemetryDock`,
  `Pagination`, `StatusBadge`, `SearchBox`, `FacetSidebar`, `CartDrawer`, `OrderDetailModal`)
  and modular views in `web/src/views/` (`StoreView`, `ProductDetailView`, `OrdersView`,
  `AdminView`, `MonitoringApp`).
- Eliminated header duplication between `rizzdb-demo-shop` and `rizzdb-otel` via shared
  `AppHeader`, eliminated HTML-entity highlight corruption via JSX-safe `splitHighlight`, and
  compiled self-contained static bundles directly into `crates/rizzdb-demo-shop/assets/`
  (27.4 kB gzipped JS) and `crates/rizzdb-otel/assets/` (11.7 kB gzipped JS) so Rust and
  Docker builds remain zero-Node.
- Added a `frontend` CI job in `.github/workflows/ci.yml` running `npm ci`, `npm run check`
  (`tsc --noEmit` + Vite build), and `git diff --exit-code` on emitted asset directories.
- Verified end-to-end with an interactive Playwright + headless Chrome walkthrough across Store,
  Zero-State & FTS Search, Laptops, Live Telemetry Dock, Cart/Checkout/Orders, paginated Admin
  Inventory & Reviews, Monitoring Overview, and Trace Waterfall with 0 console errors, 0 page
  errors, and visual inspection of all 9 screenshots.

