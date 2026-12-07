---
id: MS-0017
title: "Demo polish, engine Top-N lookup join, and Preact UI"
status: active
created: 2026-12-07
---

# MS-0017 — Demo polish, engine Top-N lookup join, and Preact UI

## Goal

Fix real engine, observability, and UX defects surfaced by live testing of the 1M-row RizzShop
demo without adding demo-specific query workarounds, then migrate the Store, Admin, and
Monitoring frontends onto a shared Preact + TypeScript + Vite codebase.

## Exit criteria

- **E1 (Engine Top-N PK lookup join — ISS-0147):** `SELECT ... FROM child JOIN parent ON parent.id = child.fk ORDER BY child.id DESC LIMIT N [OFFSET O]` executes as a streaming PK lookup join in `O(LIMIT)` memory without materializing large PK-joined tables; `/admin/inventory` and `/admin/reviews` succeed well within the 128 MiB demo memory budget using standard SQL joins.
- **E2 (Monitoring root-span & Telemetry Dock UX — ISS-0148):** OTel Overview and Trace Explorer identify entry-point spans correctly even when an external load balancer supplies `traceparent` / `X-Cloud-Trace-Context`, render small-data charts clearly, and the bottom Live Telemetry Dock makes full rows clickable and links to the matching Monitoring tab (`traces` vs. `logs`).
- **E3 (Demo UX, DB-backed global FTS suggest & Admin pagination — ISS-0149):** Zero-state and live global full-text typeahead run against RizzDB without HTML-entity highlighting bugs or false spec matches, manual `Customer ID` switching is replaced by an automatic session customer from the database, category switches cleanly reset filters, and all Admin tables paginate via standard SQL `LIMIT`/`OFFSET`.
- **E4 (Shared Preact + TypeScript + Vite UI — ISS-0150):** Store, Admin, and Monitoring (embedded and standalone) share typed Preact components (`AppHeader`, `TelemetryDock`, `Pagination`, `DataTable`, etc.), build cleanly in CI and Docker, and pass a headless Chrome Playwright walkthrough with zero console/page errors.

## Protocol

- Engine fixes belong in `rizzdb-query` / `rizzdb-otel` as general capabilities (never demo-specific query workarounds), backed by unit/integration tests and differential checks.
- Every UI change is verified via `node --check` (or `tsc --noEmit` + Vite build once on Preact) and a headless Chrome Playwright walkthrough capturing and visually inspecting screenshots with zero console/page errors.
- Work proceeds one issue at a time on `main` (`ISS-0147` → `ISS-0148` → `ISS-0149` → `ISS-0150`), closing `MS-0017` once E1–E4 are met and verified in CI and live deployment.

