---
id: ADR-0048
title: "Shared Preact frontend compiling to embedded assets"
status: accepted
created: 2026-12-07
issues: [ISS-0150]
---

# ADR-0048 — Shared Preact frontend compiling to embedded assets

- **Related:** ADR-0047 (`rizzdb-otel` Monitoring UI)

## Context

The vanilla `innerHTML` frontends in `crates/rizzdb-demo-shop/assets/` and
`crates/rizzdb-otel/assets/` grew past 3,300 lines with duplicated navigation/telemetry markup and
CSS, manual DOM event re-binding, and HTML-entity escaping bugs. At the same time, RizzDB binaries
and Cloud Run container images should remain self-contained Rust builds with no Node.js runtime or
build-time requirement for Rust-only work.

## Decision

1. **Shared `web/` workspace (Preact + strict TypeScript + Vite).** All Store, Admin, and
   Monitoring UI sources live in `web/src/` (`web/package.json`, `web/tsconfig.json`) and share
   typed components (`AppHeader`, `TelemetryDock`, `Pagination`, `SearchBox`, `FacetSidebar`,
   `MonitoringApp`, etc.).
2. **Pre-built static assets embedded by Rust.** `web/build.mjs` compiles two self-contained IIFE
   bundles (`app.js` + `styles.css`) directly into `crates/rizzdb-demo-shop/assets/` and
   `crates/rizzdb-otel/assets/`. Those compiled assets are committed to git and embedded into the
   Rust binaries, so `cargo build`, `cargo test`, and Docker builds need no Node.js toolchain.
3. **CI drift gate.** The `frontend` job in `.github/workflows/ci.yml` runs `npm ci`,
   `npm run check` (`tsc --noEmit` + Vite build), and `git diff --exit-code` on both asset
   directories whenever `web/` or Rust code pushes to `main`.

## Alternatives considered

- **Staying on vanilla `innerHTML` JS:** zero build step, but mounting duplication across Store,
  Admin, and Monitoring and recurring XSS/escaping bugs.
- **React/Next.js or a separate Node server:** much larger client/dependency footprint and breaks
  single-binary Rust deployment.
- **Invoking `npm` from `build.rs`:** forces Node.js into every `cargo` build, test container, and
  Docker image stage.

## Consequences

- Shared typed UI with small bundles (~27 kB gzipped shop JS, ~12 kB gzipped monitoring JS) and a
  ~1.3 s dual-bundle build, while Rust-only contributors never need Node.js installed.
- Any edit under `web/` must run `(cd web && npm run check)` and commit the regenerated assets
  under `crates/rizzdb-demo-shop/assets/` and `crates/rizzdb-otel/assets/` (enforced in CI).
