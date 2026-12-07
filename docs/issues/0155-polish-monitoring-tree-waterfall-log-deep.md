---
id: ISS-0155
title: "Polish Monitoring tree waterfall, log deep-linking, minute-aligned charts, and Telemetry Dock"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0155 — Polish Monitoring tree waterfall, log deep-linking, minute-aligned charts, and Telemetry Dock

## Goal

- Post-deploy user walkthrough on `demo.rizzdb.com` identified concrete Monitoring and Telemetry
  Dock UX gaps:
  - Bottom `TelemetryDock` truncated API paths around 16 chars (`POST /api/events...`) despite ample
    horizontal room because column 3 was fixed at `124px`.
  - Monitoring Overview showed raw `SQL / Explain`, manual `Refresh`, and raw `Prometheus /metrics`
    links on the landing toolbar, and chart X-axis ticks shifted every second (`14:29:54`) because
    buckets were unaligned to whole-minute intervals.
  - Trace Waterfall rendered spans as a flat list (so phase child spans could appear out of hierarchy
    above their parent SQL span), and correlated logs inside a trace could neither expand inline nor
    deep-link to a specific log entry in Logs.

## Outcome

- Aligned `crates/rizzdb-otel/src/store.rs` `overview()` time-series buckets cleanly to whole-minute
  / whole-hour boundaries (`60s` for 5m/15m, `120s` for 1h, `900s` for 6h, `3600s` for 24h+) and
  formatted chart X-axis labels and tooltips with `fmtHourMin` (`HH:MM`) in
  `web/src/views/MonitoringApp.tsx`.
- Added `"id"` and `"trace_id"` to correlated logs returned by `get_trace` in
  `crates/rizzdb-otel/src/store.rs` so every correlated log can be deep-linked directly.
- Replaced the flat waterfall in `web/src/views/MonitoringApp.tsx` with a parent-child span tree
  (`buildSpanTree`) with crisp tree connectors and distinct styling for `rizzdb.phase.*` child spans.
- Made correlated logs inside Trace Waterfall expandable inline to show structured JSON attributes
  with one-click `Open in Logs →` deep-links (`/monitoring/?tab=logs&log=<id>`), added permalink
  highlighting, `Copy Log Link`, and Log-to-SQL `EXPLAIN ANALYZE →` actions in Logs.
- Removed `Refresh`, top-bar `SQL / Explain`, and raw `Prometheus /metrics ↗` from Monitoring
  Overview, styled `.ctrl-select` with balanced custom SVG chevrons, added smooth drawer transitions
  in `web/src/styles/monitoring.css`, and fixed `.insp-row` / `.insp-log-row` grid templates in
  `web/src/styles/shop.css` so Telemetry Dock routes use the full available width.
- Verified with `npm --prefix web run check`, `node --check`, `cargo nextest run -p rizzdb-otel`,
  and desktop + mobile Playwright walkthrough inspecting all screenshots with zero errors.

