---
id: MS-0016
title: "Observability OTel rollups, ingest and time-series compression"
status: active
created: 2026-12-07
---

# MS-0016 — Observability OTel rollups, ingest and time-series compression

## Goal

Bring `rizzdb-otel` analytical rollups, OTLP ingest throughput, and time-series/log storage density
into ClickHouse/DuckDB/VictoriaMetrics territory while keeping zero new C dependencies (`ADR-0050`)
([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)):

- **SQL-pushed OTel overview rollups** (`ISS-0143`), replacing the 50,000-row client-side scan in
  `OtelStore::overview` (`173.2 ms` vs DuckDB `2.2 ms` → `<8 ms`, 20–50× speedup).
- **Batched OTLP ingest & adaptive WAL footprint** (`ISS-0144`), reducing per-row insert overhead
  over HTTP JSON and avoiding oversized preallocated WAL segments on small observability/event
  stores.
- **Delta-of-delta timestamp and Gorilla/XOR metric compression** (`ISS-0145`), inspired by
  `refs/victoriametrics/lib/encoding/nearest_delta2.go` and `float.go`, cutting OTel non-WAL disk
  footprint from ~`138 B/rec` to `<50 B/rec` in pure zero-dependency Rust.

## Exit criteria

- **E1 — SQL-pushed OTel `overview()` rollup (`ISS-0143`):** `OtelStore::overview` pushes summary
  KPIs, per-service/per-route rollups, error counts, and 30 time-bucket rollups into columnar SQL
  `GROUP BY` queries (with bounded quantile histogram/sampling for p50/p95/p99), cutting Probe D1
  `overview` warm p50 from `173.2 ms` to **`<8 ms`** on 20k spans while matching exact totals,
  error counts, service/route counts, and bucket sums.
- **E2 — Batched OTLP ingest & adaptive WAL sizing (`ISS-0144`):** OTLP traces/logs/metrics ingest
  uses batched multi-row engine inserts (avoiding per-row SQL prepare/dispatch overhead) with
  optional group/async durability mode for telemetry streams, increasing Probe D1 OTLP JSON ingest
  throughput by **`≥2×`** (`≥35k / ≥45k / ≥60k rec/s` for spans / logs / metrics), and small
  embedded/OTel/event stores size initial WAL segments adaptively so a fresh `<5 MiB` database keeps
  WAL footprint **`≤4 MiB`** (down from `20–32 MiB`).
- **E3 — Delta-of-delta timestamps & XOR float column encoding (`ISS-0145`):** `rizzdb-lsm` column
  storage adds pure-Rust `Encoding::Delta2` (for `I64` / `Timestamp` columns) and
  `Encoding::FloatXor` (Gorilla/Chimp XOR with optional LZ4 block framing, zero new C dependencies
  per `ADR-0050`), cutting Probe D1 80k-record non-WAL OTel storage density from `138 B/rec` to
  **`<50 B/rec`** with full round-trip, bit-flip corruption, and differential column-scan parity
  tests.
- **E4 — Live `rizzdb-demo-shop` `/monitoring` verification:** All `rizzdb-otel` and
  `rizzdb-demo-shop` tests pass and `/api/otel/overview`, OTLP dogfooding ingest, and disk footprint
  are verified on a release build.

## Protocol

- **Probe D1 reproducible OTel harness (`rizzdb-experiment otel-probe`, plain release build):**
  20,000 spans + 20,000 logs + 40,000 metrics (`80,000` records total) ingested via `OtelStore`
  OTLP/HTTP JSON batches on column-primary tables with full indexes + checkpoint. Measure:
  - Ingest throughput (`rec/s` for spans, logs, metrics)
  - Disk footprint: total bytes, WAL bytes, and non-WAL `B/rec`
  - Warm p50 latency (25 repeats) for `overview`, `error_traces`, `trace_by_id`, `logs_search`,
    and `metrics_rollup`
  - Small-store WAL test: fresh `<1k`-record OTel DB WAL bytes after checkpoint/open.
- Compare before/after and against the DuckDB / ClickHouse Probe D1 baselines in
  [perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md).
