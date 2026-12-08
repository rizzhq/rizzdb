---
id: ISS-0171
title: "Build frontend assets in container/deploy and serve from disk instead of committing bundles"
status: done
priority: P2
depends: []
created: 2026-12-07
adrs: [ADR-0048]
closed: 2026-12-08
---

# ISS-0171 — Build frontend assets in container/deploy and serve from disk instead of committing bundles

## Goal

Compiled and minified Vite bundles (`app.js` and `styles.css` in `crates/rizzdb-demo-shop/assets/`
and `crates/rizzdb-otel/assets/`, ~270 KB total) are currently committed to git and embedded into
the Rust binaries via `include_str!` (ADR-0048). Committing generated frontend artifacts pollutes
git diffs and history, introduces merge-conflict churn on `web/` edits, and requires a CI drift
gate (`git diff --exit-code` in `.github/workflows/ci.yml`).

Stop committing compiled frontend assets and switch to building them at container/deploy time and
serving them from disk at runtime:

- **Remove compiled artifacts from git:** Delete the committed `app.js` and `styles.css` bundles
  from `crates/rizzdb-demo-shop/assets/` and `crates/rizzdb-otel/assets/`, configure `web/build.mjs`
  to emit into an untracked output directory (e.g. `web/dist/shop` and `web/dist/otel`), and add it
  to `.gitignore`.
- **Serve static assets from disk at runtime:** Replace `include_str!` for compiled JS/CSS in
  `crates/rizzdb-demo-shop/src/http.rs` and `crates/rizzdb-otel/src/http.rs` with runtime static
  file serving from a configurable assets directory (e.g. `--assets-dir` / `RIZZDB_ASSETS_DIR`,
  defaulting to the local `web/dist/` output). If the directory is absent, return a clear fallback
  message/status on UI routes so Rust compilation and `cargo test --workspace` continue to work
  with zero Node.js dependency, and local frontend iteration (`vite build --watch` or Vite dev
  server) requires no Rust recompilation.
- **Multi-stage Docker build:** Add a `node:22-slim AS web-builder` stage to
  `crates/rizzdb-demo-shop/Dockerfile` that runs `npm ci && npm run build` and copies the built
  assets into the `runtime` image (e.g. `/usr/share/rizzdb/assets`) with the assets path configured
  in the image environment/entrypoint.
- **CI and tests:** Remove the `git diff --exit-code` drift gate from `.github/workflows/ci.yml`
  (keeping `npm ci` + `npm run check`), update `crates/rizzdb-demo-shop/tests/http_api.rs` and
  `crates/rizzdb-otel/tests/otel_backend.rs` so workspace tests do not depend on pre-built JS
  bundles while still testing static file serving (e.g. against a temp directory fixture), and keep
  container smoke tests in `.github/workflows/deploy-demo.yml` verifying the real built UI assets.
- **Docs & ADR:** Add a dated amendment to `ADR-0048` and update `AGENTS.md` to reflect the
  build-at-deploy / runtime-served asset workflow.

## Outcome

Removed all committed Vite bundles from git and switched both UI servers to build-at-deploy /
runtime disk serving:

- **Untracked build output:** Deleted `app.js` and `styles.css` from
  `crates/rizzdb-demo-shop/assets/` and `crates/rizzdb-otel/assets/` (retaining only the small
  hand-authored `index.html` shells). Updated `web/build.mjs` to emit into `web/dist/shop/` and
  `web/dist/otel/` (`emptyOutDir: true`; already in `.gitignore`) and added `web/node_modules/`
  and `web/dist/` to `.dockerignore`.
- **Runtime static file serving:** Replaced `include_str!` for JS/CSS in
  `crates/rizzdb-otel/src/http.rs` and `crates/rizzdb-demo-shop/src/http.rs` with runtime reads
  from `--assets-dir` / `RIZZDB_ASSETS_DIR` (default `web/dist`). Added `bind_with_assets` to both
  HTTP servers and `--assets-dir` CLI flags to both binaries. Missing bundles return `503 Service
  Unavailable` with actionable build/configuration guidance on UI routes while `/api/*`, `/v1/*`,
  and `/metrics` stay available, and on-disk rebuilds take effect without recompiling Rust.
- **Container & CI/CD:** Added a `node:22-slim AS web-builder` stage to
  `crates/rizzdb-demo-shop/Dockerfile` copying `/web/dist` into `/usr/share/rizzdb/assets` with
  `ENV RIZZDB_ASSETS_DIR=/usr/share/rizzdb/assets`. Replaced the `git diff --exit-code` drift check
  in `.github/workflows/ci.yml` with non-empty `web/dist/{shop,otel}` output checks, and expanded
  the container smoke test in `.github/workflows/deploy-demo.yml` to verify `/`, `/styles.css`,
  `/app.js`, `/monitoring`, `/otel.css`, and `/otel.js`.
- **Tests & Docs:** Updated `crates/rizzdb-demo-shop/tests/{http_api.rs,otel_monitoring.rs}` and
  `crates/rizzdb-otel/tests/otel_backend.rs` to test static serving (including live on-disk reload
  and missing-directory 503 fallback) against temp fixtures with zero Node.js dependency. Added the
  2026-12-08 amendment to `ADR-0048` and updated `AGENTS.md`.
- **Verification:** Passed `cargo fmt --all --check`, `cargo clippy --workspace --all-targets`
  (debug & release) and `--lib --bins` (`-D warnings`), `cargo xtask check-disallowed`,
  `cargo doc --workspace --no-deps` (default & `--all-features`), `cargo test --doc --workspace`,
  `cargo nextest run --workspace --profile ci` (1,522/1,522 passed with `web/dist/` absent),
  `scripts/check-bench-plain.py`, `(cd web && npm ci && npm run check)`,
  `docker build --target web-builder -f crates/rizzdb-demo-shop/Dockerfile`, and headless browser
  walkthrough across `/`, `/admin`, and `/monitoring` served from `web/dist/` with zero
  console/page/server errors.

