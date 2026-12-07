---
id: ISS-0130
title: "OTel observability backend, Monitoring UI, and demo-shop dogfooding"
status: done
priority: P1
milestone: MS-0012
depends: []
created: 2026-12-06
closed: 2026-12-06
adrs: [ADR-0047]
---

# ISS-0130 — OTel observability backend, Monitoring UI, and demo-shop dogfooding

## Goal

Build a self-contained OpenTelemetry observability backend (`crates/rizzdb-otel`) backed by
column-primary RizzDB tables with a GCP Monitoring / Cloud Trace-inspired Web UI, and dogfood
it directly inside `rizzdb-demo-shop` (`/monitoring` + external OTLP export for traces, logs,
and metrics).

## Design & Implementation

1. **`crates/rizzdb-otel` (library + `rizzdb-otel` standalone binary):**
   - **Schema (`src/schema.rs`):** Column-primary tables `otel_spans`, `otel_logs`, and
     `otel_metrics` (`CREATE TABLE IF NOT EXISTS ... WITH (storage = 'column')`) with ordered
     indexes on `(start_time_ns, id)`, `(trace_id, start_time_ns, id)`, `(timestamp_ns, id)`,
     `(name, timestamp_ns, id)`, bitmap indexes on `(service_name, status_code)` /
     `(service_name, severity_text)` / `(service_name, name, metric_type)`, and a full-text
     index on `otel_logs (body, attributes_json)`.
   - **Ingest, Retention & Analytics (`src/store.rs`):** `OtelStore` ingests standard OTLP/HTTP
     JSON payloads (`v1/traces`, `v1/logs`, `v1/metrics` supporting `gauge`, `sum`, `histogram`),
     enforces window TTL retention (`enforce_retention(cutoff_ns)` deleting aged rows +
     checkpoint), and serves real-time analytical rollups (`overview` with p50/p95/p99 latency
     buckets, error rate, throughput, route breakdown, and live `DatabaseMetrics`; `list_traces`;
     `get_trace` span waterfall + correlated logs; `query_logs`; `query_metrics`).
   - **HTTP Server & Monitoring UI (`src/http.rs`, `assets/{index.html,styles.css,app.js}`):**
     Zero-dependency HTTP/1.1 keep-alive server (`OtelHttpServer`) plus reusable
     `dispatch_otel_request` router serving `/v1/{traces,logs,metrics}`, `/api/otel/*`,
     Prometheus `/metrics`, and the 4-view Monitoring UI (`Overview`, `Trace Explorer` with span
     waterfall + SQL/plan/profile attribute inspector + correlated logs, `Log Explorer` with
     severity chips & trace-jump links, `Metrics Explorer` with SVG time-series chart & bucket
     stats).
2. **Demo-shop dogfooding (`crates/rizzdb-demo-shop`):**
   - Embedded `OtelStore` sharing the shop database (`ShopApp::otel_store()`), non-blocking
     `LocalTelemetrySink` recording traces, structured access logs, and HTTP/RizzDB metrics
     (duration histograms, request counts, WAL/GC/cache gauges) for every shop API request
     (excluding `/api/otel/*` to prevent self-tracing loops).
   - Extended external `OTEL_EXPORTER_OTLP_ENDPOINT` exporter to emit logs and metrics alongside
     traces for non-`googleapis.com` collectors while preserving GCP Cloud Trace `/v1/traces`
     compatibility.
   - Mounted `/monitoring`, `/v1/*`, `/api/otel/*`, and `/metrics` in `DemoHttpServer` and added
     a **Monitoring** link in the storefront top navigation.
3. **Engine defect fixed via dogfooding (`crates/rizzdb-txn/src/fts.rs`):**
   - Concurrent background FTS index builds, `checkpoint()`, and `close()` raced on the shared
     `{final_name}.tmp` rename path in `FtsStore::persist_one`, intermittently returning
     `ENOENT`. Added per-index `persist_lock: Mutex<()>` on `LiveFts` to serialize persistence
     safely across all callers.

## Outcome

- `cargo test -p rizzdb-otel -p rizzdb-demo-shop`: all unit tests, `otel_backend`, `http_api`,
  and `otel_monitoring` E2E tests pass (verifying OTLP ingest, waterfall + correlated logs,
  metric/log filtering, Prometheus `/metrics`, TTL retention, reopen persistence, and
  demo-shop dogfooding).
- `node --check crates/rizzdb-otel/assets/app.js` and `crates/rizzdb-demo-shop/assets/app.js`:
  pass.
- Headless Playwright + Chrome interactive walkthrough across all 4 Monitoring views
  (`Overview`, `Trace Explorer` waterfall, `Log Explorer`, `Metrics Explorer`): `0` console
  errors, `0` page errors, all 4 screenshots visually inspected.
- Full workspace `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`,
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, and
  `cargo nextest run --workspace --profile ci`.
