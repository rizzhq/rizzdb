---
id: ISS-1mns
title: "Server stops accepting connections forever after one accept error (fd exhaustion)"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
adrs: [ADR-0055]
closed: 2026-12-12
---

# ISS-1mns — Server stops accepting connections forever after one accept error (fd exhaustion)

## Goal

Findings 5 and 14 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). The accept loop in `crates/rizzdb-server/src/lib.rs` ends on any `accept`
error (`Err(_) => break`; the metrics listener does the same). Under `RLIMIT_NOFILE=48`, opening
80 client sockets and closing them all left the process alive but refusing every later connection
(`Connection refused`) until restarted. `EMFILE`/`ENFILE`/`ECONNABORTED` are transient and each
connection holds two descriptors, so an ordinary connection burst can trigger it.

Additionally (Finding 14), safe server defaults should bound pre-auth connections separately from
authenticated slots, enable sensible default `idle_in_txn_timeout` / connection timeouts so idle
clients cannot pin snapshots indefinitely, and bound per-connection prepared-statement memory.

When this closes, transient accept errors are logged and retried with backoff, only shutdown ends
the loop, safe server resource-bound defaults are active (documented in `ADR-0055` amendment), and
tests cover descriptor exhaustion followed by recovery plus pre-auth/prepared-statement bounds.
Reproducer: `docs/reviews/2026-12-12-claude/server_liveness.py accept-emfile`.

## Behavior

- **Resilient accept loops (`crates/rizzdb-server/src/lib.rs`):**
  - Added `run_resilient_accept_loop` used by both the main `pgwire` listener and
    `serve_metrics_loop`. Transient `accept()` errors (`EMFILE`, `ENFILE`, `ECONNABORTED`,
    `ECONNRESET`, `Interrupted`, etc.) reap finished client handles, increment
    `ServerMetrics::accept_errors` (`rizzdb_server_accept_errors_total`), emit a throttled stderr
    warning (at most 1/s), sleep with exponential backoff (`5 ms` → `100 ms`), and continue; only
    server shutdown exits the loops.
- **Pre-authentication isolation and safe defaults (`crates/rizzdb-server/src/lib.rs`,
  `protocol.rs`, `bin/rizzdb-server.rs`, `ADR-0055`):**
  - Added `max_pre_auth_connections` (`DEFAULT_MAX_PRE_AUTH_CONNECTIONS = 32`, CLI
    `--max-pre-auth-connections`) and `DEFAULT_AUTH_TIMEOUT = 10s`. Unauthenticated connections hold
    a `PreAuthGuard` during startup/TLS/auth and release it upon acquiring an authenticated
    `ActiveConnGuard` (`max_connections`), preventing slowloris handshakes from consuming
    authenticated slots.
  - Enabled default `idle_in_transaction_timeout = Some(300s)` and
    `connection_timeout = Some(3600s)` in `ServerConfig::default()` (CLI flags accept `0` to
    disable).
- **Per-connection prepared-statement memory bound (`crates/rizzdb-server/src/protocol.rs`):**
  - Added `MAX_PREPARED_BYTES_PER_CONN = 4 MiB` tracked accurately across `Parse`, overwrites,
    `Close`, `DEALLOCATE`, and `DISCARD`, returning `Error::MemoryBudgetExceeded` (`SQLSTATE 53200`)
    when exceeded.

## Tests

- `crates/rizzdb-server/src/lib.rs`: `resilient_accept_loop_survives_emfile_enfile_and_recovers`
  verifying survival and recovery across `EMFILE`, `ENFILE`, `ECONNABORTED`, `Interrupted`, and
  `WouldBlock`.
- `crates/rizzdb-server/tests/suite/pgwire_extended.rs`:
  - Updated `server_config_defaults_enforce_safe_resource_bounds` for `max_pre_auth_connections`,
    `connection_timeout`, and `idle_in_transaction_timeout`.
  - Added `pgwire_pre_auth_isolation_and_prepared_statement_memory_bound` verifying separate
    pre-auth saturation (`53300`) + recovery, and per-connection 4 MiB prepared-statement cap
    (`53200`) + release on `DEALLOCATE ALL`.

## Outcome

Delivered as specified (amended `ADR-0055`; `scripts/check-closeout.py --pre-push` passed with 0
warnings):

- Replaced `Err(_) => break` in both `pgwire` and metrics accept loops with
  `run_resilient_accept_loop` (bounded exponential backoff `5 ms` → `100 ms`, throttled logging,
  `rizzdb_server_accept_errors_total` metric).
- Added pre-authentication slot isolation (`max_pre_auth_connections = 32`, `DEFAULT_AUTH_TIMEOUT =
  10s`), default idle/idle-in-txn timeouts (`3600s` / `300s`), and a `4 MiB` per-connection
  prepared-statement byte cap (`SQLSTATE 53200`).

