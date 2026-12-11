---
id: MS-0022
title: "Production hosted-server demo on GCP Kubernetes and PG+extensions parity"
status: planned
created: 2026-12-11
---

# MS-0022 — Production hosted-server demo on GCP Kubernetes and PG+extensions parity

## Goal

Prove RizzDB's hosted-server positioning ([positioning.md](../positioning.md)) in production by
converting the 1M-product e-shop demo into a decoupled, production-grade **GCP Kubernetes (GKE)**
deployment where stateless web pods and observability talk strictly to a standalone
`rizzdb-server` StatefulSet over the PostgreSQL wire protocol, and close the search/query gaps
exposed by the PostgreSQL + extensions evaluation ([pg-extensions-eval.md](../experiments/pg-extensions-eval.md)):

- True per-document term-frequency BM25 scoring and phrase search in `USING FULLTEXT` (`ISS-c0mf`);
- Preserve FTS Top-K BM25 pushdown with deterministic `ORDER BY bm25() DESC, id ASC` (`ISS-t53m`);
- Optimize ordered-index + JSON-filter Top-N pushdown and multi-index concurrent checkout
  throughput (`ISS-egeb`);
- Decouple `demo-shop` web service and OTel onto standalone `rizzdb-server` over PostgreSQL wire
  protocol (`ISS-gax7`);
- Kubernetes `/healthz`/`/readyz` probes, graceful `SIGTERM` shutdown, and automated GCS
  backup/restore (`ISS-g798`);
- Production GCP Kubernetes (GKE) cluster deployment (`StatefulSet` + `pd-ssd` PVC + stateless
  multi-replica `demo-shop` Deployment + HTTPS Ingress + monitoring) and refreshed head-to-head
  benchmark vs. PostgreSQL + extensions (`ISS-c30j`).

Exit criteria and a protocol are set with the user before the milestone becomes active.
