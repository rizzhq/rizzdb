---
id: ADR-0048
title: "Shared Preact frontend compiling to embedded assets"
status: accepted
created: 2026-12-07
issues: [ISS-0150, ISS-0171]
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

## Amendments

### 2026-12-08, ISS-0171

Decisions 2 and 3 are amended to stop committing generated JS/CSS bundles to git:

- `web/build.mjs` emits compiled bundles into untracked `web/dist/shop/` and `web/dist/otel/`
  (`web/dist/` is gitignored). Only the small hand-authored `index.html` shells remain embedded via
  `include_str!`.
- `rizzdb-demo-shop` and `rizzdb-otel` load compiled `app.js` and `styles.css` from disk at runtime
  using `--assets-dir` / `RIZZDB_ASSETS_DIR` (defaulting to `web/dist`). When the assets directory
  is absent, UI routes answer `503 Service Unavailable` with build instructions while `/api/*`,
  `/v1/*`, and `/metrics` remain available, so `cargo build` and `cargo test --workspace` stay free
  of any Node.js dependency and local frontend rebuilds take effect without recompiling Rust.
- `crates/rizzdb-demo-shop/Dockerfile` builds the bundles in a `node:22-slim AS web-builder` stage
  and copies them into `/usr/share/rizzdb/assets` with `ENV RIZZDB_ASSETS_DIR=/usr/share/rizzdb/assets`.
- The CI `frontend` job drops `git diff --exit-code` and instead verifies `npm ci`, `npm run check`,
  and non-empty outputs under `web/dist/{shop,otel}`; `.github/workflows/deploy-demo.yml`
  smoke-tests `/`, `/styles.css`, `/app.js`, `/monitoring`, `/otel.css`, and `/otel.js` against the
  built container.
