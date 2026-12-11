---
id: ISS-gax7
title: "Decouple demo-shop web service and OTel onto standalone rizzdb-server over PostgreSQL wire protocol"
status: planned
priority: P1
milestone: MS-0022
depends: [ISS-c0mf, ISS-t53m, ISS-egeb]
created: 2026-12-11
---

# ISS-gax7 — Decouple demo-shop web service and OTel onto standalone rizzdb-server over PostgreSQL wire protocol

## Goal

Convert `crates/rizzdb-demo-shop` (and the demo's OTel/events telemetry) from an embedded
single-process Cloud Run binary into the recommended production cloud architecture
([positioning.md](../positioning.md)):

- The stateless `demo-shop` web backend connects to an external `rizzdb-server` over the
  PostgreSQL wire protocol using a standard PostgreSQL client pool (`sqlx` / `tokio-postgres`) with
  TLS + SCRAM-SHA-256 authentication — zero direct embedded `rizzdb` dependency in the web serving
  path (retaining embedded `rizzdb` solely for fast container-free integration tests).
- Storefront catalog search, disjunctive faceted filtering, hot-SKU ACID checkout, admin HTAP
  dashboards, and OTel monitoring all execute end-to-end via SQL over `pgwire`.
- Provide a local Docker Compose + Kubernetes manifest stack verifying multi-replica stateless web
  pods talking to one `rizzdb-server` with zero console/page errors.
