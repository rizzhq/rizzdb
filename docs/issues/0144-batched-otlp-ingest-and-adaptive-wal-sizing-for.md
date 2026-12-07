---
id: ISS-0144
title: "Batched OTLP ingest and adaptive WAL sizing for observability workloads"
status: planned
priority: P2
milestone: MS-0016
depends: []
created: 2026-12-07
---

# ISS-0144 — Batched OTLP ingest and adaptive WAL sizing for observability workloads

## Goal

- In Probe D ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)), `rizzdb-otel` ingests
  `15.3k–25.8k rec/s` over OTLP/HTTP JSON (`store.rs:247` executes prepared single-row `INSERT`s in
  a loop maintaining 10 secondary indexes synchronously), and small OTel/Events databases retain
  `20–32 MiB` of preallocated WAL even when live data is `<5 MiB` (`rizzdb-events`: `22.7 MiB` vs
  DuckDB `2.0 MiB`).
- When closed: OTLP batch ingest uses direct multi-row engine inserts (avoiding per-row SQL
  prepared-statement dispatch overhead) and optional async/group durability for telemetry streams,
  and small databases size initial WAL segments adaptively instead of immediately preallocating
  tens of MiB.
