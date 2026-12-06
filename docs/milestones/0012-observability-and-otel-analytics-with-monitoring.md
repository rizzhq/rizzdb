---
id: MS-0012
title: "Observability and OTel analytics with Monitoring UI"
status: done
created: 2026-12-06
closed: 2026-12-06
---

# MS-0012 — Observability and OTel analytics with Monitoring UI

## Goal

RizzDB serves as a self-contained OpenTelemetry observability backend (traces, logs, and
metrics) with a Monitoring UI inspired by GCP Monitoring / Cloud Trace, dogfooded directly
by the demo service via embedded `OtelStore` and `OTEL_EXPORTER_OTLP_ENDPOINT`.

## Exit criteria

- **E1 (OTLP ingest & column-primary storage):** `crates/rizzdb-otel` ingests standard
  OTLP/HTTP JSON (`v1/traces`, `v1/logs`, `v1/metrics`) into column-primary RizzDB tables with
  time/trace/severity/metric indexes and supports TTL window retention (`enforce_retention`)
  and clean reopen persistence.
- **E2 (Analytics API & Monitoring UI):** Serves Overview (p50/p95/p99 latency buckets, error
  rate, throughput, route stats, live `DatabaseMetrics`), Trace Explorer (span waterfall,
  SQL/plan/profile attribute inspector, correlated logs), Log Explorer (severity/text/trace
  filters), Metrics Explorer (time-series chart + bucket stats), and Prometheus `/metrics`.
- **E3 (Demo-shop dogfooding):** `rizzdb-demo-shop` continuously records traces, structured
  logs, and HTTP/engine metrics into its embedded `OtelStore`, exposes `/monitoring`, and
  forwards logs & metrics alongside traces to external OTLP collectors.
- **E4 (Verification):** Automated E2E tests (`otel_backend`, `otel_monitoring`) and headless
  Playwright + Chrome walkthrough of all 4 Monitoring views pass with zero console/page errors
  and visually verified screenshots.

## Protocol

1. Run `cargo test -p rizzdb-otel -p rizzdb-demo-shop` (unit + `otel_backend` + `otel_monitoring`).
2. Run `node --check crates/rizzdb-otel/assets/app.js` and a headless Playwright + Chrome
   walkthrough against a live `rizzdb-demo-shop` instance, capturing and visually inspecting
   Overview, Trace Waterfall, Log Explorer, and Metrics Explorer screenshots.
3. Verify full workspace lints, rustdoc, and `cargo nextest run --workspace --profile ci`.

## Outcome

All exit criteria met in `ISS-0130` (including fixing a real concurrent FTS persistence rename
race in `crates/rizzdb-txn/src/fts.rs` discovered during dogfooding).
