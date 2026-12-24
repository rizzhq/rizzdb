# Operating `rizzdb-server`

`rizzdb-server` is RizzDB's standalone PostgreSQL v3.0 wire-protocol server. It exposes SQL over
TCP/TLS (`--listen`, default `127.0.0.1:5432`), optional HTTP health/readiness/metrics endpoints
(`--metrics-listen`), and an offline read-only verifier (`rizzdb-server verify --data <dir>`).

## Quick start

```bash
RIZZDB_PASSWORD=change-me rizzdb-server \
  --data /var/lib/rizzdb \
  --listen 0.0.0.0:5432 \
  --metrics-listen 0.0.0.0:9100 \
  --user rizzdb \
  --tls-cert /etc/rizzdb/tls/tls.crt \
  --tls-key /etc/rizzdb/tls/tls.key \
  --require-tls \
  --backup-root /backups \
  --allow-maintenance \
  --shutdown-drain-secs 30
```

## Authentication & TLS

- Prefer `--password-file <path>` or `RIZZDB_PASSWORD` over `--password` so credentials do not
  appear in process argument lists.
- `rizzdb-server` pre-derives its SCRAM-SHA-256 verifier once at startup (`ADR-0111`). Over TLS,
  it advertises `SCRAM-SHA-256-PLUS` (`tls-server-end-point` channel binding, RFC 5929) alongside
  `SCRAM-SHA-256` and rejects GS2 `y` downgrade attempts.
- Unknown usernames receive a deterministic per-(username, instance) mock salt and run the full
  SCRAM exchange before failing with SQLSTATE `28P01`.
- Enable `--require-tls` in any non-loopback deployment so cleartext startup packets are rejected
  with `28000` before authentication.

## Health, readiness, and metrics

When `--metrics-listen <addr>` is set, `rizzdb-server` serves HTTP/1.1 on that address:

| Endpoint | Purpose | Response |
| --- | --- | --- |
| `GET /healthz` | Process liveness probe | `200 OK` while the server process is alive |
| `GET /readyz` | Traffic readiness probe | `200 OK` after WAL recovery completes; `503 Service Unavailable` once draining or shutting down |
| `GET /metrics` | Prometheus scrape endpoint | Engine, LSM, WAL, MVCC, query memory pool, and server connection/timeout counters |

## Graceful `SIGTERM` shutdown

On `SIGTERM` or `SIGINT`, `rizzdb-server` executes a two-phase drain (`ADR-0110`):

1. Flips `/readyz` to `503` and stops accepting new `Startup` sessions (returning `57P01` while
   keeping the inline `CancelRequest` fast-path open).
2. Closes idle connections with `57P01` and allows active in-flight transactions up to
   `--shutdown-drain-secs` (default `30` s) to commit or roll back.
3. Escalates to fast shutdown if the deadline elapses (or a second signal arrives), cancelling
   remaining queries, sealing the WAL, and calling `Database::close()` cleanly so rolling restarts
   leave zero unreferenced `.run` orphans on subsequent `rizzdb-server verify --data` checks.

## Production container image

Build the non-root, digest-pinned container image from the repository root:

```bash
docker build -f crates/rizzdb-server/Dockerfile -t rizzdb-server:latest .
```

The image runs as `UID 10001` (`rizzdb`), uses `STOPSIGNAL SIGTERM`, exposes ports `5432` and
`9100`, and is compatible with Kubernetes `readOnlyRootFilesystem: true` when `/data` and `/backups`
are mounted as writable volumes.

## Online backups and cold restore

`rizzdb-server` supports consistent online backups via `BACKUP TO '<subdir>'` (under
`--backup-root`, requiring `--allow-maintenance`). `scripts/rizzdb-backup.py` automates online
backup, offline verification, object-storage upload (`gs://`, `s3://`, or `file://`), and cold
bootstrap onto a fresh node:

```bash
# Take an online backup, verify it, and upload to GCS/S3
RIZZDB_PASSWORD=... python3 scripts/rizzdb-backup.py backup \
  --host 127.0.0.1 --port 5432 --user rizzdb --tls \
  --staging-root /backups \
  --uri gs://my-bucket/rizzdb

# Cold-bootstrap an empty data directory from the latest backup
python3 scripts/rizzdb-backup.py restore \
  --uri gs://my-bucket/rizzdb \
  --target-dir /data

# Run a local end-to-end backup -> wipe -> restore -> verify smoke test
python3 scripts/rizzdb-backup.py --server-bin target/debug/rizzdb-server smoke
```

## Offline verification

Run read-only integrity verification against a stopped data directory (or a backup staging
directory) without locking or mutating files:

```bash
rizzdb-server verify --data /var/lib/rizzdb --json
```
