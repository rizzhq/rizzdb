---
id: ISS-0153
title: "3-tab Monitoring redesign with rich span inspection and Trace-to-SQL EXPLAIN Workbench"
status: planned
priority: P1
depends: []
created: 2026-12-07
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
