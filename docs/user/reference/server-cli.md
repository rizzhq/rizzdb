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
| `--readonly-user <name>` | *(disabled)* | Optional dedicated read-only wire principal (requires `--user` and a distinct username plus `--readonly-password-file`, `--readonly-password-env`, `--readonly-password`, or `RIZZDB_READONLY_PASSWORD`; pins `transaction_read_only = on` / `default_transaction_read_only = on` and disables maintenance commands). |
| `--readonly-password-file <path>` | *(env `RIZZDB_READONLY_PASSWORD`)* | Read password for `--readonly-user` from file. |
| `--readonly-password-env <VAR>` | `RIZZDB_READONLY_PASSWORD` | Custom environment variable holding the password for `--readonly-user`. |
| `--readonly-password <secret>` | *(none)* | Plaintext password argument for `--readonly-user` (avoid in production). |
| `--auth-method scram\|cleartext` | `scram` | Wire auth method (`SCRAM-SHA-256`, plus `SCRAM-SHA-256-PLUS` over TLS). |
| `--tls-cert <pem>` / `--tls-key <pem>` | *(disabled)* | Enable TLS (`SSLRequest`) using PEM cert and private key. |
| `--require-tls` | `false` | Reject non-TLS connections before authentication. |
| `--max-connections <n>` | `128` | Maximum concurrent authenticated sessions. |
| `--max-pre-auth-connections <n>` | `32` | Maximum concurrent unauthenticated handshakes. |
| `--connection-timeout-secs <n>` | `3600` | Idle/maximum connection timeout. |
| `--idle-in-txn-timeout-secs <n>` | `300` | Abort idle open transactions so MVCC snapshots are released. |
| `--statement-timeout-secs <n>` | `30` | Per-statement execution deadline (`57014` on timeout). |
| `--shutdown-drain-secs <n>` | `30` | Maximum grace period to drain active transactions on `SIGTERM`/`SIGINT`. |
| `--memory-budget-mb <n>` | *(`60%` of effective RAM)* | Engine memory budget in MiB (auto-sized from cgroup/host RAM when omitted; falls back to `256` MiB if unreadable). |
| `--query-memory-limit-mb <n>` | *(`12.5%` of budget)* | Shared memory cap across active query operators (defaults to the engine query memory share). |
| `--soft-memory-limit-mb <n>` | *(`80%` of effective RAM)* | Soft process memory ceiling in MiB driving the background memory-pressure watchdog (cache eviction at `80%`, admission rejection at `90%`, heaviest-query cancellation with `53200` at `100%`; auto-sized when both `--memory-budget-mb` and `--soft-memory-limit-*` are omitted). |
| `--soft-memory-limit-bytes <n>` | *(auto-sized)* | Soft process memory ceiling in bytes (alternative to `--soft-memory-limit-mb`). |
| `--workers <n>` | *(`1..=4` by CPU quota)* | Background maintenance worker threads (`0..=64`; auto-sized from cgroup/host CPU limit when omitted). |
| `--write-set-spill-bytes <n>` | *(default)* | Per-transaction write-buffer spill threshold in bytes. |
| `--metrics-listen <addr>` | *(disabled)* | HTTP bind address for `/healthz`, `/readyz`, `/metrics`, and `/metrics.json`. |
| `--allow-maintenance` | `false` | Permit SQL `CHECKPOINT`, `COMPACT`, `VERIFY DATABASE`, and `BACKUP TO` over the wire. |
| `--backup-root <dir>` | *(disabled)* | Root directory confining SQL `BACKUP TO '<name>'` targets (also requires `--allow-maintenance`; symlink traversal is rejected). |
| `--scrub-interval-secs <n>` | *(disabled)* | Enable periodic background checksum scrubbing. |
| `--scrub-bytes-per-sec <n>` | *(default)* | I/O rate limit for background checksum scrubbing. |

## Environment Variables

| Variable | Used by | Purpose |
| --- | --- | --- |
| `RIZZDB_PASSWORD` | `rizzdb-server`, `scripts/rizzdb-backup.py` | Password for `--user` when `--password-file` is not set. |
| `RIZZDB_READONLY_PASSWORD` | `rizzdb-server` | Password for `--readonly-user` when `--readonly-password-file` and `--readonly-password-env` are not set. |

## HTTP Endpoints (`--metrics-listen`)

| Endpoint | Purpose | Status Codes |
| --- | --- | --- |
| `GET /healthz` | Process liveness probe | `200 OK` |
| `GET /readyz` | Traffic readiness probe | `200 OK` when ready; `503 Service Unavailable` during startup or drain |
| `GET /metrics` | Prometheus text exposition | `200 OK` |
| `GET /metrics.json` | JSON metrics snapshot | `200 OK` |

## Prometheus Metric Families

`/metrics` exports stateless engine, server, process, runtime, and storage telemetry covering:

- **Connections & sessions:** active/total connections, auth failures, statement/idle timeouts.
- **Transactions & MVCC:** commits, rollbacks, conflicts, active snapshots, GC horizon lag.
- **Storage & durability:** WAL bytes/syncs, memtable flushes, LSM compactions, cache hit/miss,
  memory pool utilization, live heap drift (`rizzdb_memory_process_allocated_bytes`,
  `rizzdb_memory_untracked_bytes`, `rizzdb_memory_soft_limit_bytes`), and memory-pressure watchdog
  state (`rizzdb_memory_working_set_bytes`, `rizzdb_memory_pressure_level`,
  `rizzdb_memory_pressure_evictions_total`, `rizzdb_memory_pressure_rejections_total`,
  `rizzdb_memory_pressure_cancellations_total`).
- **Process & container runtime:** standard Prometheus `process_*` metrics (`process_start_time_seconds`,
  `process_cpu_seconds_total`, `process_cpu_user_seconds_total`, `process_cpu_system_seconds_total`,
  `process_resident_memory_bytes`, `process_resident_memory_peak_bytes`, `process_open_fds`,
  `process_max_fds`, `process_threads`) and detected container/host ceilings
  (`rizzdb_runtime_info`, `rizzdb_runtime_cpu_limit`, `rizzdb_runtime_memory_limit_bytes`,
  `rizzdb_runtime_cgroup_memory_bytes`).
- **Disk & database footprint (when `--data` is set):** filesystem capacity and headroom
  (`rizzdb_storage_disk_total_bytes`, `rizzdb_storage_disk_available_bytes`) plus on-disk bytes
  grouped by data, WAL, indexes, and metadata (`rizzdb_storage_db_*`).
- **Integrity scrubbing:** `rizzdb_scrub_*` counters for bytes checked, runs completed, and detected
  corruption errors.
