---
id: MS-0017
title: "Demo polish, engine Top-N lookup join, and Preact UI"
status: done
created: 2026-12-07
closed: 2026-12-08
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

## Outcome

Closed on 2026-12-08 with all 4 exit criteria met (plus two follow-up polish issues `ISS-0p4g` and
`ISS-czj2`):

- **E1 — Met (`ISS-0147`):** Streaming PK/index lookup join with `ORDER BY ... LIMIT` pushdown
  merged and verified (`limit_pk_lookup_join_handles_chained_joins_order_by_offset_and_tight_budget`,
  155/155 `rizzdb-query` CI tests).
- **E2 — Met (`ISS-0148`):** External `traceparent` root-span detection, small-data Overview
  charts, and clickable Telemetry Dock deep links shipped and verified.
- **E3 — Met (`ISS-0149`, later upgraded to keyset cursors in `ISS-czj2`):** 100% DB-backed FTS
  typeahead, automatic session customer, clean category filter reset, and unified pagination
  verified via integration tests and live demo deployment.
- **E4 — Met (`ISS-0150`, extended in `ISS-0p4g` and `ISS-0171`):** Shared Preact + TypeScript +
  Vite UI (`web/`) for Store, Admin, and Monitoring (including system resources & enriched Storage
  Engine Health) builds cleanly in CI and Docker (`web/dist/` served from disk) and passed
  headless Chrome Playwright walkthroughs with zero console/page errors.


