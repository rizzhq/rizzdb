---
id: ISS-c30j
title: "Deploy production hosted rizzdb-server and stateless demo-shop on GCP"
status: planned
priority: P1
milestone: MS-0024
depends: [ISS-gax7, ISS-g798]
created: 2026-12-11
---

# ISS-c30j — Deploy production hosted rizzdb-server and stateless demo-shop on GCP

## Goal

Deploy the decoupled e-shop demo onto GCP as RizzDB's live hosted-server reference architecture
(choosing between a GKE `StatefulSet` cluster or a lower-cost GCE `rizzdb-server` VM + stateless
Cloud Run `demo-shop` frontend with user approval of GCP spend and sizing per
[development-process.md](../development-process.md)):

- Persistent `rizzdb-server` backed by `pd-ssd`, TLS + SCRAM-SHA-256 auth, `/healthz`/`/readyz`
  probes, Prometheus metrics, and scheduled GCS backups;
- Stateless multi-replica `demo-shop` communicating strictly over PostgreSQL wire protocol to
  `rizzdb-server`, behind HTTPS (`demo.rizzdb.com`);
- End-to-end verification under live load (storefront search/facets, concurrent checkout, admin
  HTAP dashboard, OTel monitoring, rolling restart, and backup/restore drill).
