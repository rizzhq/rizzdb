---
id: ADR-0047
title: "Column-primary OpenTelemetry observability crate"
status: accepted
created: 2026-12-07
issues: [ISS-0130, ISS-0p4g]
---

# ADR-0047 — Column-primary OpenTelemetry observability crate

- **Related:** ADR-0015 (column-primary tables), ADR-0029 (ordered indexes), ADR-0046 (full-text
  indexes)

## Context

Dogfooding RizzDB on real observability telemetry (traces, structured logs, metrics) exercises
column-primary analytical scans, time-ordered lookups, faceted filtering, and full-text log search
simultaneously, while giving deployments like `rizzdb-demo-shop` a built-in Monitoring UI without
running a separate Jaeger/Loki/Prometheus stack.

## Decision

1. **Separate workspace crate (`crates/rizzdb-otel`).** `rizzdb-otel` ships both a library
   (`OtelStore`, `OtelHttpServer`, `dispatch_otel_request`) and a standalone binary, built
   strictly on the public `rizzdb::Database` SQL/embedding facade with zero internal engine hooks.
2. **Column-primary OTel schema (`crates/rizzdb-otel/src/schema.rs`).** `ensure_schema` creates
   three `WITH (storage = 'column')` tables idempotently (`otel_spans`, `otel_logs`,
   `otel_metrics`) paired with time- and trace-ordered indexes (`USING ORDERED`), low-cardinality
   bitmap indexes (`USING BITMAP` on `service`, `status_code`, `http_status`, `severity_text`,
   `name`), and a full-text index on `otel_logs (body, service, attributes_json)`.
3. **Standard OTLP/HTTP JSON ingest and dual deployment.** `OtelStore` ingests OTLP/HTTP JSON
   (`POST /v1/traces`, `/v1/logs`, `/v1/metrics`), enforces TTL retention (`enforce_retention`),
   exposes Prometheus `/metrics` and `/api/otel/*` JSON queries, and can either run standalone or
   mount in-process into an application server (as in `rizzdb-demo-shop` at `/monitoring`,
   excluding `/api/otel/*` from self-tracing to prevent feedback loops) alongside external OTLP
   export.

## Alternatives considered

- **Building OTel tables into `rizzdb-txn`:** couples the core storage/transaction engine to an
  application-specific schema and HTTP surface.
- **Keeping monitoring code inside `rizzdb-demo-shop`:** prevents standalone reuse and mixes
  observability storage with storefront domain logic.
- **External observability stack only:** loses single-binary dogfooding and direct trace-to-SQL
  `EXPLAIN` inspection against the same RizzDB instance.

## Consequences

- Every OTel feature acts as an end-to-end user of RizzDB's public SQL, column-primary storage,
  and index surfaces (`ISS-0130` immediately surfaced and fixed a concurrent FTS persistence race).
- Adding `rizzdb-otel` adds one crate above `rizzdb`; core crates remain unaffected.
- Planned `MS-0016` work (SQL-pushed overview rollups, batched OTLP ingest, time-series encoding)
  evolves inside this crate and the public engine surface.

## Amendments

### 2026-12-08, ISS-0p4g

`OtelStore` gains a lightweight, zero-extra-dependency host/container resource collector
(`crates/rizzdb-otel/src/system.rs`) exposed under `system` in `/api/otel/overview`, alongside
the full `DatabaseMetrics` snapshot and a deterministic `engine.status` (`healthy` / `warning` /
`degraded`):

- **Determinism boundary (`ADR-0011`).** Reading `/proc/self/*`, `/proc/meminfo`,
  `/sys/fs/cgroup/*` (v2/v1), and `rustix::fs::statvfs` lives strictly inside `rizzdb-otel`,
  never in `rizzdb-txn` or `rizzdb-lsm`. Core crates expose only deterministic engine capacities
  and counters (`block_cache.capacity_bytes`, `lsm.memtable_bytes`, `lsm.write_buffer_bytes`,
  `lsm.max_open_runs`).
- **Container-aware and zero-new-deps.** On Linux containers (Cloud Run, Docker), memory and CPU
  quotas use cgroup v2/v1 limits first and fall back to host `/proc/meminfo` /
  `available_parallelism()`. Disk usage and DB directory breakdown require an explicit optional
  `OtelConfig::data_dir` (cached with a 5 s TTL) so `SimVfs` and non-Linux hosts degrade cleanly
  to `null` without pulling in `sysinfo` or `unsafe` FFI.
- **No idle DB writes.** Live sparkline history (`system.history`) is kept in a bounded
  in-memory ring buffer (120 samples) updated on poll, avoiding background DB writes when idle
  or breaking deterministic `otel_metrics` row counts in tests.
