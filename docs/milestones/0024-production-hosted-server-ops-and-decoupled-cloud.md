---
id: MS-0024
title: "Production hosted-server ops and decoupled cloud demo"
status: planned
created: 2026-12-11
---

# MS-0024 — Production hosted-server ops and decoupled cloud demo

## Goal

Prove RizzDB's hosted-server positioning ([positioning.md](../positioning.md)) as both a live demo
and a **reusable production deployment blueprint** ("CloudNativePG guarantees and UX inside one
zero-sidecar binary"):

- Rewrite the `rizzdb-server` connection runtime and `protocol.rs` monolith (`server-ops` cut in
  [`readiness-rubric.md`](../readiness-rubric.md)): real `SIGTERM`/`SIGINT` signal handling with
  event-driven/non-blocking accept wakeup (replacing self-connect and 100 ms `SO_RCVTIMEO`
  polling), cooperative cancellation across `BACKUP`/`VERIFY`/`CHECKPOINT`/`COMPACT`, dedicated
  `CancelRequest` fast-path + pre-derived SCRAM verifier + metered wire frames/`Bind` parameters
  and timed `Parse`/`Describe`, pull-based streaming portals for `Execute(max_rows > 0)`,
  fatal-on-panic connection teardown (no post-panic `&mut SessionState` reuse), and full
  `QueryMemoryPool`/`statement_timeout`/`SessionGucs` parity in the embedded `rizzdb` facade;
- Native server ops in `rizzdb-server`: HTTP `/healthz`/`/readyz` probes, Prometheus `/metrics`,
  graceful `SIGTERM` drain, production non-root `Dockerfile`, and object-storage-first GCS/S3
  backup + bootstrap/restore (`ISS-g798`);
- Enforce the honest Snapshot Isolation contract across all `pgwire` startup parameters, `options`,
  and `SET` / `BEGIN` surfaces so unsupported isolation levels (including `SERIALIZABLE`) and
  `READ ONLY` mode are never silently downgraded (`ISS-dgmp`);
- Park background index coverage waits instead of spinning CPU (`ISS-0077`) and keep debug-build
  connection threads within stack bounds at the parser's depth limits (`ISS-0x2n`);
- Decouple `demo-shop` web service and OTel onto standalone `rizzdb-server` over `pgwire` using
  standard PostgreSQL connection pooling (`ISS-gax7`, after `ISS-2wpb` and `ISS-e62k`), shipping
  two official blueprints from the same image: `deploy/compose/` (single-node VM/local) and
  `deploy/k8s/` (`StatefulSet` + PVC + `rizzdb-rw` Service + `PodDisruptionBudget` + `CronJob`
  backup + stateless multi-replica `demo-shop` Deployment);
- Deploy live `demo.rizzdb.com` on a cost-efficient single GCE VM running `k3s` + `pd-ssd` +
  automatic TLS (~$20/mo) using the exact `deploy/k8s/` manifests, and validate portability on a
  managed Kubernetes cluster (e.g., ephemeral GKE smoke test) (`ISS-c30j`);
- Add concise operational server documentation (`docs/server.md` — CLI flags, `SCRAM-SHA-256`/TLS,
  probes, timeouts and memory limits, `/metrics`, backup/restore, and maintenance commands) once the
  `MS-0024` server ops surface lands.

Exit criteria and a protocol are set with the user before the milestone becomes active.
