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

Deploy the decoupled e-shop demo onto GCP as RizzDB's live hosted-server reference blueprint
(subject to user approval of GCP spend and sizing per [development-process.md](../development-process.md)):

- **Live cost-efficient deployment (~$20/mo):** Single GCE VM with `pd-ssd` running `k3s` and the
  exact `deploy/k8s/` manifests (`rizzdb-server` `StatefulSet` with TLS + SCRAM-SHA-256 +
  `/healthz`/`/readyz` + `/metrics` + `CronJob` GCS backups, plus stateless multi-replica
  `demo-shop` talking strictly over `pgwire` behind automatic HTTPS at `demo.rizzdb.com`);
- **Managed Kubernetes portability check:** Verify the same `deploy/k8s/` manifests cleanly deploy
  and pass smoke tests on a standard managed Kubernetes cluster (e.g., ephemeral GKE cluster torn
  down immediately after verification);
- **Live drills:** End-to-end verification under load (storefront search/facets, concurrent
  checkout, admin HTAP dashboard, OTel monitoring, rolling pod restart, and cold bootstrap/restore
  from GCS backup).
