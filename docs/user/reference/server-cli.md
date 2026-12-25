# Server CLI & Metrics Reference

Complete reference for `rizzdb-server` commands, flags, environment variables, HTTP endpoints, and
Prometheus metrics. For operational workflows, see [Operating `rizzdb-server`](../guides/operating.md).

## Subcommands

```bash
rizzdb-server [OPTIONS]                        # Start PostgreSQL v3.0 wire server
rizzdb-server verify --data <dir> [--json]     # Offline read-only integrity check (non-zero on corruption)
```

## Server Flags

| Flag | Default | Purpose |
| --- | --- | --- |
| `--data <dir>` | *(in-memory)* | Database directory (opened if present, created if empty). |
| `--listen <addr>` | `127.0.0.1:5432` | TCP bind address for PostgreSQL wire connections. |
| `--storage row\|column` | `row` | Default table storage layout when `WITH (storage = ...)` is omitted. |
| `--user <name>` | *(any user)* | Required username (requires `--password-file`, `--password`, or `RIZZDB_PASSWORD`). |
| `--password-file <path>` | *(env `RIZZDB_PASSWORD`)* | Read password from file (preferred over `--password`). |
| `--password <secret>` | *(none)* | Plaintext password argument (avoid in production). |
| `--auth-method scram\|cleartext` | `scram` | Wire auth method (`SCRAM-SHA-256`, plus `SCRAM-SHA-256-PLUS` over TLS). |
| `--tls-cert <pem>` / `--tls-key <pem>` | *(disabled)* | Enable TLS (`SSLRequest`) using PEM cert and private key. |
| `--require-tls` | `false` | Reject non-TLS connections before authentication. |
| `--max-connections <n>` | `128` | Maximum concurrent authenticated sessions. |
| `--max-pre-auth-connections <n>` | `32` | Maximum concurrent unauthenticated handshakes. |
| `--connection-timeout-secs <n>` | `3600` | Idle/maximum connection timeout. |
| `--idle-in-txn-timeout-secs <n>` | `300` | Abort idle open transactions so MVCC snapshots are released. |
| `--statement-timeout-secs <n>` | `30` | Per-statement execution deadline (`57014` on timeout). |
| `--shutdown-drain-secs <n>` | `30` | Maximum grace period to drain active transactions on `SIGTERM`/`SIGINT`. |
| `--query-memory-limit-mb <n>` | `32` | Shared memory cap across active query operators (defaults to the engine query memory share). |
| `--soft-memory-limit-mb <n>` | *(disabled)* | Soft process heap ceiling in MiB that triggers cache eviction and rejects new allocations before OS OOM. |
| `--soft-memory-limit-bytes <n>` | *(disabled)* | Soft process heap ceiling in bytes (alternative to `--soft-memory-limit-mb`). |
| `--write-set-spill-bytes <n>` | *(default)* | Per-transaction write-buffer spill threshold in bytes. |
| `--metrics-listen <addr>` | *(disabled)* | HTTP bind address for `/healthz`, `/readyz`, `/metrics`, and `/metrics.json`. |
| `--allow-maintenance` | `false` | Permit SQL `CHECKPOINT`, `COMPACT`, and `VERIFY DATABASE` over the wire. |
| `--backup-root <dir>` | *(disabled)* | Root directory confining SQL `BACKUP TO '<name>'` targets. |
| `--scrub-interval-secs <n>` | *(disabled)* | Enable periodic background checksum scrubbing. |
| `--scrub-bytes-per-sec <n>` | *(default)* | I/O rate limit for background checksum scrubbing. |

## Environment Variables

| Variable | Used by | Purpose |
| --- | --- | --- |
| `RIZZDB_PASSWORD` | `rizzdb-server`, `scripts/rizzdb-backup.py` | Password for `--user` when `--password-file` is not set. |

## HTTP Endpoints (`--metrics-listen`)

| Endpoint | Purpose | Status Codes |
| --- | --- | --- |
| `GET /healthz` | Process liveness probe | `200 OK` |
| `GET /readyz` | Traffic readiness probe | `200 OK` when ready; `503 Service Unavailable` during startup or drain |
| `GET /metrics` | Prometheus text exposition | `200 OK` |
| `GET /metrics.json` | JSON metrics snapshot | `200 OK` |

## Prometheus Metric Families

`/metrics` exports engine and server telemetry covering:

- **Connections & sessions:** active/total connections, auth failures, statement/idle timeouts.
- **Transactions & MVCC:** commits, rollbacks, conflicts, active snapshots, GC horizon lag.
- **Storage & durability:** WAL bytes/syncs, memtable flushes, LSM compactions, cache hit/miss,
  memory pool utilization, and live heap drift (`rizzdb_memory_process_allocated_bytes`,
  `rizzdb_memory_untracked_bytes`, `rizzdb_memory_soft_limit_bytes`).
- **Integrity scrubbing:** `rizzdb_scrub_*` counters for bytes checked, runs completed, and detected
  corruption errors.
