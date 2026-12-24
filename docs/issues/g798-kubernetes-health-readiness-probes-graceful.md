---
id: ISS-g798
title: "Kubernetes health/readiness probes, graceful SIGTERM shutdown, and GCS backup/restore for rizzdb-server"
status: done
priority: P1
milestone: MS-0024
depends: [ISS-r141]
created: 2026-12-11
closed: 2026-12-24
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

## Outcome

- `/healthz`, `/readyz` (`200` / `503`), `/metrics`, and two-phase `SIGTERM`/`SIGINT` drain with
  zero-orphan `Database::close()` were delivered in `ISS-r141` (`ADR-0110`).
- Added production non-root (`UID 10001`), digest-pinned multi-stage
  `crates/rizzdb-server/Dockerfile` (`debian:trixie-slim@sha256:110eb732...`, `STOPSIGNAL SIGTERM`,
  `readOnlyRootFilesystem: true` compatible) and verified container build + `--read-only` non-root
  execution locally with Docker.
- Added `scripts/rizzdb-backup.py` (`backup`, `restore`, `smoke` subcommands supporting `gs://`,
  `s3://`, and `file://` backends using Python stdlib pgwire SCRAM-SHA-256 + `rizzdb-server verify`)
  and verified end-to-end backup → wipe → cold restore → verify → query with 3/3 rows and zero
  data loss.
- Added concise operator guide `docs/server.md` and linked it from `docs/README.md`.
- Verified `CHECK_SCRIPTS_SKIP_SHELLCHECK=1 ./scripts/check-scripts.py` (shellcheck not run) and
  `./scripts/records.py check`.

