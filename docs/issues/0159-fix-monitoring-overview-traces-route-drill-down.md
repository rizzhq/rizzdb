---
id: ISS-0159
title: "Fix Monitoring Overview -> Traces route drill-down filtering (full scan window, route_str matching, window_secs sync)"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0159 — Fix Monitoring Overview -> Traces route drill-down filtering (full scan window, route_str matching, window_secs sync)

## Goal

Clicking a route row in Monitoring Overview (e.g. `GET /api/admin/dashboard` -> `/monitoring/traces?q=GET+%2Fapi%2Fadmin%2Fdashboard`) could show zero traces because:
1. `OtelStore::list_traces` capped its scan to `limit * 20` (1,200 spans), whereas `OtelStore::overview` scanned `max_scan_rows` (20,000 spans).
2. `list_traces` text search did not match the formatted `"METHOD /route"` string (`route_str`).
3. `MonitoringApp` did not preserve `window_secs` in the URL or guard against racing `loadTraces` calls on tab transition / `popstate`.

## Outcome

- `crates/rizzdb-otel/src/store.rs`: `list_traces` now scans up to `self.config.max_scan_rows` whenever a filter (`query`, `status`, `min_ms`) is set and matches against the formatted `route_str` (`"METHOD /route"`).
- `web/src/views/MonitoringApp.tsx`: added `window_secs` URL persistence, monotonic request sequence guard (`tracesSeqRef`) in `loadTraces`, and `popstate` re-fetching for `/monitoring/traces?q=...`.
- Added regression test `filtered_trace_search_matches_overview_route_across_full_scan_window` in `crates/rizzdb-otel/tests/otel_backend.rs` and verified end-to-end via Playwright click + direct reload of `/monitoring/traces?q=GET+%2Fapi%2Fadmin%2Fdashboard` with zero console/page errors.

