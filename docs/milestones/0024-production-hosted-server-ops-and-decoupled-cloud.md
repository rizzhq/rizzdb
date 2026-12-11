---
id: MS-0024
title: "Production hosted-server ops and decoupled cloud demo"
status: planned
created: 2026-12-11
---

# MS-0024 — Production hosted-server ops and decoupled cloud demo

## Goal

Prove RizzDB's hosted-server positioning ([positioning.md](../positioning.md)) in production by
hardening `rizzdb-server` for unattended cloud operation and converting the 1M-product e-shop demo
into a decoupled architecture where stateless web services and OTel telemetry talk strictly to a
standalone `rizzdb-server` over the PostgreSQL wire protocol:

- HTTP `/healthz`/`/readyz` probes, graceful `SIGTERM` shutdown, production non-root `Dockerfile`,
  and automated GCS backup/restore (`ISS-g798`);
- Park background index coverage waits instead of spinning CPU (`ISS-0077`);
- Decouple `demo-shop` web service and OTel onto standalone `rizzdb-server` over `pgwire` using
  standard PostgreSQL connection pooling (`ISS-gax7`, after `ISS-2wpb` and `ISS-e62k`);
- Production cloud deployment on GCP (GKE `StatefulSet` or GCE + Cloud Run, sized with the user
  before spend) with rolling-restart and backup/restore drills (`ISS-c30j`).

Exit criteria and a protocol are set with the user before the milestone becomes active.
