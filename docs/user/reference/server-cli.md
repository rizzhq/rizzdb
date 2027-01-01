# Server CLI & Metrics Reference

Complete reference for `rizzdb-server` commands, flags, environment variables, HTTP endpoints, and
Prometheus metrics. For operational workflows, see [Operating `rizzdb-server`](../guides/operating.md).

**Quick navigation:** [Subcommands](#subcommands) ·
[Server Flags](#server-flags) ·
[Environment Variables](#environment-variables) ·
[HTTP Endpoints](#http-endpoints) ·
[Prometheus Metric Families](#prometheus-metric-families)

---

## Subcommands

```bash
rizzdb-server [OPTIONS]                        # Start PostgreSQL v3.0 wire server
rizzdb-server verify --data <dir> [--json]     # Offline read-only integrity check (non-zero on corruption)
```

---

## Server Flags

### Storage & Network

| Flag | Default | Purpose |
| --- | --- | --- |
| `--data <dir>` | *(in-memory)* | Database directory (opened if present, created if empty). |
| `--listen <addr>` | `127.0.0.1:5432` | TCP bind address for PostgreSQL wire connections. |
| `--storage row\|column` | `row` | Default table storage layout when `WITH (storage = ...)` is omitted. |

### Authentication & TLS

| Flag | Default | Purpose |
| --- | --- | --- |
| `--user <name>` | *(any user)* | Required username (requires `--password-file`, `--password`, or `RIZZDB_PASSWORD`). |
| `--password-file <path>` | *(env `RIZZDB_PASSWORD`)* | Read password from file (preferred over `--password`). |
| `--password <secret>` | *(none)* | Plaintext password argument (avoid in production). |
| `--readonly-user <name>` | *(disabled)* | Optional dedicated read-only wire principal (requires `--user`, a distinct username, and a readonly password source; enforces `READ ONLY` and disables maintenance commands). |
| `--readonly-password-file <path>` | *(env `RIZZDB_READONLY_PASSWORD`)* | Read password for `--readonly-user` from file. |
| `--readonly-password-env <VAR>` | `RIZZDB_READONLY_PASSWORD` | Custom environment variable holding the password for `--readonly-user`. |
| `--readonly-password <secret>` | *(none)* | Plaintext password argument for `--readonly-user` (avoid in production). |
| `--auth-method scram\|cleartext` | `scram` | Wire auth method (`SCRAM-SHA-256`, plus `SCRAM-SHA-256-PLUS` over TLS). |
| `--tls-cert <pem>` / `--tls-key <pem>` | *(disabled)* | Enable TLS (`SSLRequest`) using PEM cert and private key. |
| `--require-tls` | `false` | Reject non-TLS connections before authentication. |

### Connections, Timeouts & Shutdown

| Flag | Default | Purpose |
| --- | --- | --- |
| `--max-connections <n>` | `128` | Maximum concurrent authenticated sessions. |
| `--max-pre-auth-connections <n>` | `32` | Maximum concurrent unauthenticated handshakes. |
| `--connection-timeout-secs <n>` | `3600` | Idle/maximum connection timeout (`0` disables). |
| `--idle-in-txn-timeout-secs <n>` | `300` | Abort idle open transactions so MVCC snapshots are released (`0` disables). |
| `--statement-timeout-secs <n>` | `30` | Per-statement execution deadline (`57014` on timeout; `0` disables). |
| `--shutdown-drain-secs <n>` | `30` | Maximum grace period to drain active transactions on `SIGTERM` (`SIGINT` triggers immediate fast shutdown; a second `SIGTERM` or `SIGINT` during drain escalates immediately). |

### Memory & Concurrency

| Flag | Default | Purpose |
| --- | --- | --- |
| `--memory-budget-mb <n>` | *(`60%` of effective RAM)* | Engine memory budget in MiB (auto-sized from cgroup/host RAM; falls back to `256` MiB if unreadable). |
| `--query-memory-limit-mb <n>` | *(`12.5%` of budget)* | Shared memory cap across active query operators. |
| `--soft-memory-limit-mb <n>` | *(`80%` of effective RAM)* | Soft process memory ceiling driving the memory-pressure watchdog (evict at `80%`, reject at `90%`, cancel heaviest query with `53200` at `100%`; defaults to `80%` of effective RAM when both `--memory-budget-mb` and `--soft-memory-limit-*` are omitted, or auto-derives to `4/3 × memory_budget` capped at effective RAM when `--memory-budget-mb` is set). |
| `--soft-memory-limit-bytes <n>` | *(auto-sized)* | Soft process memory ceiling in bytes (alternative to `--soft-memory-limit-mb`). |
| `--workers <n>` | *(`1..=4` by CPU quota)* | Background maintenance worker threads (`0..=64`; auto-sized from cgroup/host CPU limit). |
| `--write-set-spill-bytes <n>` | *(default)* | Per-transaction write-buffer spill threshold in bytes. |

### Observability, Maintenance & Integrity

| Flag | Default | Purpose |
| --- | --- | --- |
| `--metrics-listen <addr>` | *(disabled)* | HTTP bind address for `/healthz`, `/readyz`, `/metrics`, and `/metrics.json`. |
| `--allow-maintenance` | `false` | Permit SQL `CHECKPOINT`, `COMPACT`, `VERIFY DATABASE`, and `BACKUP TO` over the wire. |
| `--backup-root <dir>` | *(disabled)* | Root directory confining SQL `BACKUP TO '<name>'` targets (requires `--allow-maintenance`; symlink traversal is rejected). |
| `--scrub-interval-secs <n>` | *(disabled)* | Enable periodic background checksum scrubbing. |
| `--scrub-bytes-per-sec <n>` | *(default)* | I/O rate limit for background checksum scrubbing. |

---

## Environment Variables

| Variable | Used by | Purpose |
| --- | --- | --- |
| `RIZZDB_PASSWORD` | `rizzdb-server`, `scripts/rizzdb-backup.py` | Password for `--user` when `--password-file` is not set. |
| `RIZZDB_READONLY_PASSWORD` | `rizzdb-server` | Password for `--readonly-user` when `--readonly-password-file` and `--readonly-password-env` are not set. |

---

## HTTP Endpoints

Served when `--metrics-listen <addr>` is configured:

| Endpoint | Purpose | Status Codes |
| --- | --- | --- |
| `GET /healthz` | Process liveness probe | `200 OK` |
| `GET /readyz` | Traffic readiness probe | `200 OK` when ready; `503 Service Unavailable` during startup or drain |
| `GET /metrics` | Prometheus text exposition | `200 OK` |
| `GET /metrics.json` | JSON metrics snapshot | `200 OK` |

---

## Prometheus Metric Families

| Family | Key Metrics | What It Tracks |
| --- | --- | --- |
| Connections & sessions | `rizzdb_connections_*`, `rizzdb_auth_*`, `rizzdb_timeouts_*` | Active/total connections, auth failures, statement and idle-in-transaction timeouts |
| Transactions & MVCC | `rizzdb_txn_*`, `rizzdb_mvcc_*` | Commits, rollbacks, write conflicts, active snapshots, GC horizon lag |
| Storage & durability | `rizzdb_wal_*`, `rizzdb_lsm_*`, `rizzdb_cache_*` | WAL bytes/syncs, memtable flushes, LSM compactions, block/row cache hits & misses |
| Memory & watchdog | `rizzdb_memory_process_allocated_bytes`, `rizzdb_memory_untracked_bytes`, `rizzdb_memory_soft_limit_bytes`, `rizzdb_memory_working_set_bytes`, `rizzdb_memory_pressure_level`, `rizzdb_memory_pressure_{evictions,rejections,cancellations}_total` | Pool utilization, live heap drift, and memory-pressure eviction/rejection/cancellation actions |
| Process & container runtime | `process_start_time_seconds`, `process_cpu_{,user_,system_}seconds_total`, `process_resident_memory_{,peak_}bytes`, `process_{open,max}_fds`, `process_threads`, `rizzdb_runtime_{info,cpu_limit,memory_limit_bytes,cgroup_memory_bytes}` | Standard Prometheus process telemetry and detected cgroup/host resource ceilings |
| Disk & DB footprint | `rizzdb_storage_disk_{total,available}_bytes`, `rizzdb_storage_db_*` | Filesystem capacity/headroom and on-disk bytes by data, WAL, indexes, and metadata (when `--data` is set) |
| Integrity scrubbing | `rizzdb_scrub_*` | Bytes verified, scrub runs completed, and detected checksum/corruption errors |
