# Operating `rizzdb-server`

`rizzdb-server` is RizzDB's standalone PostgreSQL v3.0 wire-protocol server. It exposes SQL over
TCP/TLS (`--listen`), optional HTTP health/readiness/metrics endpoints (`--metrics-listen`), and
an offline read-only integrity verifier (`rizzdb-server verify --data <dir>`).

For the full table of CLI flags, environment variables, and metrics, see
[Server CLI & Metrics](../reference/server-cli.md).

## Production Startup Example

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

- Pass credentials via `--password-file <path>` or `RIZZDB_PASSWORD` rather than `--password` so
  secrets stay out of process argument lists.
- Default authentication is `SCRAM-SHA-256`. Over TLS, `rizzdb-server` also advertises
  `SCRAM-SHA-256-PLUS` (`tls-server-end-point` channel binding) and rejects downgrade attempts.
- Enable `--require-tls` on any non-loopback listener so cleartext startup packets are rejected
  before authentication.
- Configure an optional dedicated read-only principal with `--readonly-user <name>` and
  `--readonly-password-file` / `RIZZDB_READONLY_PASSWORD` for analytics, BI tools, or untrusted
  read-only query endpoints; connections authenticated as that user are engine-enforced
  `READ ONLY` and cannot run maintenance commands.

## Health, Readiness & Metrics

When `--metrics-listen <addr>` is configured, `rizzdb-server` serves HTTP/1.1:

| Endpoint | Purpose | Response |
| --- | --- | --- |
| `GET /healthz` | Liveness probe | `200 OK` while the process is alive |
| `GET /readyz` | Readiness probe | `200 OK` after WAL recovery; `503` while draining or shutting down |
| `GET /metrics` | Prometheus scrape | Storage, WAL, MVCC, memory pool, connection, process, runtime limit, disk footprint, and scrub counters |
| `GET /metrics.json` | JSON snapshot | Structured JSON view of the same server and engine telemetry |

## Container-Aware Resource Sizing

On startup, `rizzdb-server` detects effective container cgroup (v2/v1) or host memory and CPU limits
and automatically sizes its defaults unless overridden on the command line:

- **Engine memory budget (`--memory-budget-mb`):** defaults to `60%` of effective RAM.
- **Soft heap admission ceiling (`--soft-memory-limit-mb`):** defaults to `80%` of effective RAM
  when both `--memory-budget-mb` and `--soft-memory-limit-*` are omitted, or auto-derives to
  `4/3 × memory_budget` (capped at effective RAM when detected, and at least `memory_budget`) when
  `--memory-budget-mb` is set without `--soft-memory-limit-*`, reclaiming caches and rejecting
  runaway allocations cleanly before the OS OOM killer intervenes.
- **Background maintenance workers (`--workers`):** defaults to `1..=4` threads based on effective
  CPU quota.

Resolved ceilings are logged at startup (`event=resource_limits`) and exported on `/metrics`
(`rizzdb_runtime_*`).

## Graceful `SIGTERM` Shutdown & `SIGINT` Fast Shutdown

On `SIGTERM`, `rizzdb-server` performs a two-phase drain:

1. Flips `/readyz` to `503` and rejects new connections while keeping `CancelRequest` active.
2. Closes idle connections and gives in-flight transactions up to `--shutdown-drain-secs` (default
   `30` s) to finish.
3. Escalates on deadline or on a second `SIGTERM` or `SIGINT`, cancels remaining queries, seals the
   WAL, and closes the database cleanly.

On `SIGINT` (for example `Ctrl-C`), `rizzdb-server` skips the drain window and triggers immediate
fast shutdown (`shutdown_fast`), cancelling active queries, sealing the WAL, and closing cleanly.

## Container Image & Deployment Templates

Build the non-root container image from the repository root:

```bash
docker build -f crates/rizzdb-server/Dockerfile -t rizzdb-server:latest .
```

The image runs as `UID 10001` (`rizzdb`), uses `STOPSIGNAL SIGTERM`, exposes ports `5432` and
`9100`, and supports Kubernetes `readOnlyRootFilesystem: true` with `/data` and `/backups` mounted
as writable volumes. Ready-to-adapt deployment templates live in
[`deploy/compose/`](../../../deploy/compose/README.md) (Docker Compose) and
[`deploy/k8s/`](../../../deploy/k8s/README.md) (Kubernetes StatefulSet, probes, PDB, and backup
CronJob).

## Maintenance, Backups & Integrity Verification

### Online SQL maintenance (`--allow-maintenance`)

Run outside a transaction block:

```sql
CHECKPOINT;                  -- Flush dirty state and advance WAL truncation
COMPACT TABLE products;      -- Trigger compaction for a table
VERIFY DATABASE;             -- Online read-only checksum & cross-structure verification
```

### Online backup & cold restore (`--allow-maintenance` + `--backup-root <dir>`)

`BACKUP TO '<subdir>'` requires both `--allow-maintenance` and `--backup-root`, and writes a
consistent point-in-time snapshot strictly inside `--backup-root` (rejecting symlinks and
non-empty targets) without blocking concurrent reads or writes. `scripts/rizzdb-backup.py`
automates online backup, offline verification, upload to `gs://`, `s3://`, or `file://`, and cold
restore onto a fresh node:

```bash
# Backup, verify, and upload to GCS or S3
RIZZDB_PASSWORD=... python3 scripts/rizzdb-backup.py backup \
  --host 127.0.0.1 --port 5432 --user rizzdb --tls \
  --staging-root /backups \
  --uri gs://my-bucket/rizzdb

# Cold-bootstrap an empty data directory from the latest backup
python3 scripts/rizzdb-backup.py restore \
  --uri gs://my-bucket/rizzdb \
  --target-dir /data
```

### Offline verification & background scrubbing

Verify a stopped data directory or backup snapshot without mutating files (non-zero exit on any
corruption):

```bash
rizzdb-server verify --data /var/lib/rizzdb --json
```

To continuously detect latent storage bit-rot while running, enable rate-limited background
scrubbing (`--scrub-interval-secs 3600 --scrub-bytes-per-sec 10485760`) and monitor
`rizzdb_scrub_*` metrics.
