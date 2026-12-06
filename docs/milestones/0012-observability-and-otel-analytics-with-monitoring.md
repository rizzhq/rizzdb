---
id: MS-0012
title: "Observability and OTel analytics with Monitoring UI"
status: planned
created: 2026-12-06
---

# MS-0012 — Observability and OTel analytics with Monitoring UI

## Goal

RizzDB serves as a self-contained OpenTelemetry observability backend (traces, logs, and
metrics) with a Monitoring UI inspired by GCP Monitoring / Cloud Trace, dogfooded directly
by the demo service via `OTEL_EXPORTER_OTLP_ENDPOINT`.

- **Ingest:** OTLP/HTTP JSON endpoints (`v1/traces`, `v1/logs`, `v1/metrics`) stored in
  column-primary RizzDB tables with time-ordered / trace-id indexes and retention (TTL
  deletion of aged windows).
- **Analytics & UI:** Trace explorer with span waterfall and SQL-profile correlation,
  structured log explorer with service/severity/text filters, and time-bucketed metric and
  latency (p50/p95/p99, error rate, throughput) dashboards.
- **Engine validation:** Exercises append-heavy time-series ingestion, retention/GC under
  continuous writes, text/JSON filtering, and real-time analytical rollups in one binary.

Exit criteria and a protocol are set with the user before the milestone becomes active.
