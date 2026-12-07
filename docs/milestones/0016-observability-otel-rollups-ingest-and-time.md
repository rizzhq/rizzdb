---
id: MS-0016
title: "Observability OTel rollups, ingest and time-series compression"
status: planned
created: 2026-12-07
---

# MS-0016 — Observability OTel rollups, ingest and time-series compression

## Goal

Bring `rizzdb-otel` analytical rollups, OTLP ingest throughput, and time-series/log storage density
into ClickHouse/DuckDB/VictoriaMetrics territory
([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)):

- **SQL-pushed OTel overview rollups** (`ISS-0143`), replacing the 50,000-row client-side scan in
  `OtelStore::overview` (`173.2 ms` vs DuckDB `2.2 ms` → `<5 ms`, 35–50× speedup).
- **Batched OTLP ingest & adaptive WAL footprint** (`ISS-0144`), reducing per-row insert overhead
  over HTTP JSON and avoiding oversized preallocated WAL segments on small observability/event
  stores.
- **Delta-of-delta timestamp/metric encoding and Zstd compression** (`ISS-0145`), inspired by
  `refs/victoriametrics/lib/encoding/nearest_delta2.go` and `mergeset`, cutting OTel non-WAL disk
  footprint from ~`138 B/rec` toward `25–50 B/rec`.

Exit criteria and a protocol are finalized with the user before activating this milestone.
