---
id: ISS-g798
title: "Kubernetes health/readiness probes, graceful SIGTERM shutdown, and GCS backup/restore for rizzdb-server"
status: planned
priority: P1
milestone: MS-0024
depends: [ISS-r141]
created: 2026-12-11
---

# ISS-g798 — Kubernetes health/readiness probes, graceful SIGTERM shutdown, and GCS backup/restore for rizzdb-server

## Goal

Prepare `rizzdb-server` for unattended production operation inside a Kubernetes `StatefulSet`:

1. Expose HTTP `/healthz` (liveness) and `/readyz` (readiness after recovery/WAL replay completes)
   alongside `/metrics` (Prometheus scrape format).
2. Implement clean `SIGTERM` / `SIGINT` graceful shutdown: stop accepting new connections, drain
   in-flight transactions up to a configurable grace period, seal WAL, and call `Database::close()`
   so rolling restarts drain background flushes/compactions and retire queues cleanly (preventing
   torn-tail recovery and eliminating unreferenced `.run` `orphan_file` findings on subsequent
   read-only `rizzdb-server verify --data` runs).
3. Add a production `Dockerfile` for `rizzdb-server` (non-root, digest-pinned base image) plus an
   object-storage-first backup & bootstrap/restore workflow (`BACKUP TO` → GCS/S3 bucket via K8s
   `CronJob`, clean cold bootstrap of a fresh node from object storage, and a restore smoke test
   proving zero data loss).
