---
id: ISS-gax7
title: "Decouple demo-shop web service and OTel onto standalone rizzdb-server over PostgreSQL wire protocol"
status: done
priority: P1
milestone: MS-0024
depends: [ISS-2wpb, ISS-e62k]
created: 2026-12-11
closed: 2026-12-24
adrs: [ADR-0041]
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
- Ship two official deployment blueprints built from the same `rizzdb-server` and `demo-shop`
  images — `deploy/compose/` (single-node VM / local Docker Compose) and `deploy/k8s/`
  (CloudNativePG-inspired zero-sidecar `StatefulSet` + PVC + `rizzdb-rw` Service +
  `PodDisruptionBudget` + `CronJob` backup + multi-replica `demo-shop` Deployment) — verified
  locally with zero console/page errors.

## Outcome

- Added zero-`tokio` synchronous PostgreSQL v3 connection pool [`pg_pool.rs`](crates/rizzdb-demo-shop/src/pg_pool.rs)
  supporting TLS (`rustls`), `SCRAM-SHA-256-PLUS` / `SCRAM-SHA-256`, Simple & Extended Query, and
  explicit transactions.
- Added stateless decoupled web backend [`pg_shop.rs`](crates/rizzdb-demo-shop/src/pg_shop.rs)
  activated via `--database-url` / `DATABASE_URL` and `--metrics-url` / `RIZZDB_METRICS_URL` in
  `crates/rizzdb-demo-shop/src/main.rs` — zero embedded `Database` opened in decoupled mode,
  serving storefront search/FTS, disjunctive brand facets, ACID `SELECT ... FOR UPDATE` checkout,
  HTAP analytics, read-only SQL explorer, `/healthz`/`/readyz`, and OTel SQL span + `/metrics`
  scraping strictly over `pgwire`.
- Shipped official deployment blueprints in `deploy/compose/` (validated with `docker compose config`)
  and `deploy/k8s/` (CloudNativePG-inspired zero-sidecar `StatefulSet`, PVCs, `rizzdb-rw`/`rizzdb-hl`
  Services, `PodDisruptionBudget`, backup `CronJob`, and multi-replica `demo-shop` Deployment).
- Verified with end-to-end integration test `crates/rizzdb-demo-shop/tests/pgwire_decoupled.rs`
  (20/20 `rizzdb-demo-shop` tests green) and full `scripts/check-closeout.py --pre-push`.

