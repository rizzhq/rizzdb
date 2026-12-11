---
id: ISS-c30j
title: "Deploy production GCP Kubernetes (GKE) cluster for hosted rizzdb-server and stateless demo-shop"
status: planned
priority: P1
milestone: MS-0022
depends: [ISS-gax7, ISS-g798]
created: 2026-12-11
---

# ISS-c30j — Deploy production GCP Kubernetes (GKE) cluster for hosted rizzdb-server and stateless demo-shop

## Goal

Deploy the decoupled e-shop demo onto a production-grade **Google Kubernetes Engine (GKE)**
cluster on GCP as RizzDB's live reference architecture (subject to user approval of GCP spend and
cluster sizing per [development-process.md](../development-process.md)):

- `StatefulSet` running `rizzdb-server` backed by a `pd-ssd` `PersistentVolumeClaim`, TLS +
  SCRAM-SHA-256 auth, Prometheus metrics, and scheduled GCS backups (`CronJob`);
- Stateless `Deployment` running 2+ replicas of `demo-shop` communicating strictly over PostgreSQL
  wire protocol to `rizzdb-server`, behind HTTPS Ingress (`demo.rizzdb.com`);
- End-to-end verification under live load (storefront search/facets, concurrent checkout, admin
  HTAP dashboard, OTel monitoring, rolling pod restart, and backup/restore drill) plus a refreshed
  run of [scripts/bench/pg_extensions_bench.py](../../scripts/bench/pg_extensions_bench.py)
  measuring progress against PostgreSQL + extensions.
