---
id: ISS-0156
title: "Use clean path-based routing for Monitoring views and trace/log deep links"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0156 — Use clean path-based routing for Monitoring views and trace/log deep links

## Goal

- Monitoring relied on query-parameter routing (`/monitoring?tab=traces&trace=...`,
  `/monitoring?tab=logs&log=...`) instead of clean path routes (`/monitoring/traces`,
  `/monitoring/traces/<id>`, `/monitoring/logs/<id>`).
- Span IDs shown in expanded log toolbars were plain text instead of clickable links into the
  exact span; native non-SQL RizzDB spans (e.g. `rizzdb.facets` / `FacetPath::Bitmap`) lacked an
  inline execution phase breakdown or explanation; and the collapsed Telemetry dock still displayed
  interactive controls and "Live Telemetry" instead of clean read-only metrics.

## Outcome

- Updated `crates/rizzdb-otel/src/http.rs` to serve the Monitoring UI on `/monitoring`,
  `/monitoring/overview`, `/monitoring/traces`, `/monitoring/traces/<id>`, `/monitoring/logs`,
  `/monitoring/logs/<id>` (and standalone `/traces/<id>`, `/logs/<id>`).
- Implemented clean path-based routing (`parseMonitoringLocation`, `buildMonitoringUrl`,
  `history.pushState` + `popstate` support, plus backwards-compatible normalization of legacy
  `?tab=` links) in `web/src/views/MonitoringApp.tsx`.
- Added clickable `Span: <span_id> →` links in Logs and Correlated Logs that jump directly to
  `/monitoring/traces/<trace_id>?span=<span_id>` and auto-select the target span.
- Rendered an inline visual Execution Phase Breakdown bar directly inside Span Inspector for every
  RizzDB span with `db.rizzdb.phase_ms.*` attributes (including `rizzdb.facets`, `rizzdb.fts`, and
  `rizzdb.sql`), plus a clear note for native non-SQL Rust API spans.
- Renamed `TelemetryDock` to `Telemetry`, hid interactive controls while minimized
  (`insp-expanded-only` + subtle expand chevron), and switched all dock links to clean path URLs.

