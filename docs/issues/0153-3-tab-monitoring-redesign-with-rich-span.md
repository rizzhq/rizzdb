---
id: ISS-0153
title: "3-tab Monitoring redesign with rich span inspection and Trace-to-SQL EXPLAIN Workbench"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0153 — 3-tab Monitoring redesign with rich span inspection and Trace-to-SQL EXPLAIN Workbench

## Goal

- Monitoring currently has 4 tabs where Metrics Explorer renders `0.00` / `"No points"`, Log
  Explorer renders blank Severity badges, Trace Explorer shows generic `rizzdb.sql` child spans
  with minimal attributes, and SQL Console sits disconnected inside Admin rather than integrated
  with trace inspection.
- When closed:
  - Monitoring is streamlined to 3 clean primary tabs (**Overview**, **Traces**, **Logs**) with
    live RizzDB Engine Health & metrics integrated cleanly into Overview, plus an on-demand
    **SQL & EXPLAIN Workbench** accessible from Monitoring's toolbar, every SQL child span in
    Trace Waterfall (`"Run / EXPLAIN ANALYZE →"`), and the bottom Telemetry Dock.
  - Trace child spans display readable SQL/FTS operation summaries, full SQL text, execution
    phase breakdowns, row & cache counters, and correlated logs; Log Explorer displays colored
    severity badges (`INFO`/`WARN`/`ERROR`), quick filters, expandable JSON attributes, and
    1-click `"Open Trace →"` links.
  - Verified on both embedded `/monitoring` and standalone `rizzdb-otel` builds via Playwright.

## Outcome

- Streamlined `web/src/views/MonitoringApp.tsx` to 3 primary tabs (**Overview**, **Traces**,
  **Logs**), removing the disconnected `Metrics Explorer` tab while keeping live RizzDB Storage
  Engine Health and Prometheus `/metrics` integrated directly into Overview.
- Added clickable **Endpoints** table with `Most Frequent` / `Slowest p95` sorting that jumps
  straight to filtered Traces, quick-filter chips in Traces (`All`, `Slow >50ms`, `Errors only`,
  `Store API`, `Admin API`), readable SQL summaries in the Span Waterfall, and a structured Span
  Inspector showing full SQL, RizzDB physical plan, and all span attributes.
- Built `web/src/components/SqlWorkbench.tsx` — an on-demand slide-over **SQL & EXPLAIN ANALYZE
  Workbench** drawer accessible from Monitoring's toolbar (`SQL / Explain`), any runnable SQL span
  in Trace Waterfall (`▶ Run in SQL Workbench` / `EXPLAIN ANALYZE →`), and the bottom
  `TelemetryDock` (`SQL` link), displaying visual execution phase breakdowns, row/cache/memory
  counters, formatted `EXPLAIN ANALYZE` plans, and 5 curated HTAP presets. Hidden cleanly when
  running standalone `rizzdb-otel` outside `/monitoring`.
- Fixed blank Log Severity badges in both `MonitoringApp` and `TelemetryDock` by reading the
  OTel store's `severity` field (`l.severity || l.severity_text || "INFO"`), added severity quick
  chips, `"Hide polling noise"` toggle, expandable JSON attribute drawers, and 1-click trace links.
- Verified with `npm --prefix web run check`, `node --check`, and an interactive headless
  Playwright walkthrough on desktop (`1920×1080`) and mobile (`390×844`) with zero console/page
  errors and zero horizontal overflow (`overflowX = -15` across Overview, Traces, and Logs).

