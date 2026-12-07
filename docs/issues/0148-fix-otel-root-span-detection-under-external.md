---
id: ISS-0148
title: "Fix OTel root-span detection under external traceparent, Overview small-data charts, and Telemetry Dock UX"
status: done
priority: P1
milestone: MS-0017
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0148 — Fix OTel root-span detection under external traceparent, Overview small-data charts, and Telemetry Dock UX

## Goal

1. Fix root/entry-point span detection in `rizzdb-otel` (`overview()` and `list_traces()`):
   on Cloud Run, GCP Load Balancer injects a `traceparent` / `X-Cloud-Trace-Context` header so
   the HTTP server span carries a non-empty external `parent_span_id`. Checking
   `parent_span_id.is_empty()` caused `overview()` to report 0 requests / empty charts and
   `list_traces()` to label traces by their last DB child span (`rizzdb.sql` /
   `rizzdb.phase.ordered_read`) instead of the top-level HTTP request (`GET /api/products`).
   Detect entry-point spans whose `parent_span_id` is either empty or absent from the trace's
   local `span_id` set (preferring HTTP server spans).
2. Improve Monitoring Overview charts when data volume is small (visible data points / bars
   even with 1–2 active buckets instead of invisible polylines).
3. Polish the bottom Live Telemetry Dock so clicking anywhere on a trace or log row opens that
   detail in Monitoring, and clicking the `Open Monitoring` icon opens `/monitoring?tab=traces`
   or `/monitoring?tab=logs` matching the active dock tab.

## Outcome

- Updated `OtelStore::overview()` and `OtelStore::list_traces()` in `crates/rizzdb-otel/src/store.rs`
  to resolve local parent span IDs (`known_spans`) and rank entry-point HTTP server spans above
  child DB spans even when an external proxy/load balancer injects a `traceparent` header.
- Added regression test `external_parent_span_id_is_detected_as_entry_point_root` in
  `crates/rizzdb-otel/tests/otel_backend.rs` verifying non-zero KPIs, route breakdown, populated
  chart buckets, and top-level `GET /api/products` traces with full HTTP duration.
- Improved Overview latency and throughput SVG charts in `crates/rizzdb-otel/assets/app.js` for
  sparse datasets (zooming to active buckets, rendering point markers, guide lines, and bar value
  labels).
- Made full trace and log rows in the Live Telemetry Dock clickable links and synced the
  `Open Monitoring` icon target to `/monitoring?tab=traces` or `/monitoring?tab=logs`.

