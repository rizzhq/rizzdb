---
id: ADR-0055
title: "Server SCRAM-SHA-256 auth and safe default limits"
status: accepted
created: 2026-12-11
issues: [ISS-d3zt, ISS-1mns]
---

# ADR-0055 — Server SCRAM-SHA-256 auth and safe default limits

## Context

`rizzdb-server` previously supported only PostgreSQL cleartext password authentication (`AuthenticationCleartextPassword`), derived per-connection `CancelRequest` keys from a deterministic hash of `pid`, and defaulted `ServerConfig` (and the `rizzdb-server` CLI) to unbounded concurrent connections, unbounded query memory, and no statement timeout. Exposed outside loopback, these defaults allowed passive credential interception, trivial query cancellation spoofing, and resource exhaustion.

## Decision

1. **Default `SCRAM-SHA-256` authentication (`crates/rizzdb-server`):**
   - Add `AuthMethod::{ScramSha256, Cleartext}` (`#[default] ScramSha256`) on `AuthConfig` and `--auth-method scram|cleartext` (default `scram`) on `rizzdb-server`.
   - Implement RFC 5802 / RFC 7677 `SCRAM-SHA-256` (`AuthenticationSASL` / `Continue` / `Final`) in pure Rust with OS CSPRNG nonces and 16-byte salts (`4096` PBKDF2-HMAC-SHA-256 iterations) so `--no-default-features` (no-TLS) builds require no extra crypto crate.
   - Keep `AuthMethod::Cleartext` opt-in for legacy clients.
   - Emit a loud `stderr` warning whenever `Server::start` binds a non-loopback address without `AuthConfig`.
2. **Cryptographic cancel keys & TLS enforcement:**
   - Generate each connection's 32-bit `BackendKeyData` cancel secret from the OS CSPRNG (`random_cancel_key`) and verify `CancelRequest` keys in constant time.
   - Ignore plaintext `CancelRequest` packets when `TlsConfig::require_tls` is enabled.
3. **Safe non-zero server defaults:**
   - `ServerConfig::default()` sets `max_connections = Some(128)`, `statement_timeout = Some(30s)`, and `query_memory_limit = Some(256 MiB)`.
   - `Server::start` combines `ServerConfig::statement_timeout` with `DatabaseConfig::statement_timeout` via `min`, and creates a `QueryMemoryPool` from `query_memory_limit` when the underlying `Database` has none.
   - The `rizzdb-server` CLI inherits `ServerConfig::default()` for any omitted flag and adds `--query-memory-limit-mb <n>`.

## Alternatives considered

- **Pulling external `scram`/`sha2`/`hmac`/`pbkdf2`/`base64` crates:** Adds multiple third-party dependencies for ~200 lines of standard RFC 7677 primitives; keeping it in-crate preserves ADR-0050's minimal dependency surface and compiles identically with `--no-default-features`.
- **Refusing to start without auth on non-loopback:** Breaks containerized local/private-VPC setups that rely on network policy; warning loudly while keeping loopback default preserves ergonomics without hiding risk.

## Consequences

- Real PostgreSQL drivers (`libpq`/`psycopg`, `tokio-postgres`, `sqlx`) negotiate `SCRAM-SHA-256` automatically without sending cleartext passwords.
- Out-of-the-box `rizzdb-server` instances bound connection threads, per-statement runtime, and query memory; callers needing higher limits opt in explicitly via `ServerConfig` or CLI flags.

## Amendments

### 2026-12-12, ISS-1mns

Hardened server accept loops and expanded default resource bounds:

1. **Resilient accept loops:** Both the main `pgwire` accept loop and the HTTP metrics listener
   retry transient `accept()` errors (`EMFILE`, `ENFILE`, `ECONNABORTED`, `ECONNRESET`,
   `Interrupted`, etc.) with bounded exponential backoff (`5 ms` -> `100 ms`), throttled stderr
   logging, and a Prometheus/JSON `rizzdb_server_accept_errors_total` counter; only server
   shutdown exits the loops.
2. **Pre-authentication isolation and handshake timeout:** Added `max_pre_auth_connections`
   (default `DEFAULT_MAX_PRE_AUTH_CONNECTIONS = 32`, CLI `--max-pre-auth-connections`) and
   `DEFAULT_AUTH_TIMEOUT = 10s`. Unauthenticated slow handshakes occupy only pre-auth slots and
   release them upon transitioning to authenticated `max_connections` slots.
3. **Default idle timeouts and prepared-statement byte cap:** `ServerConfig::default()` now sets
   `idle_in_transaction_timeout = Some(300s)` (`DEFAULT_IDLE_IN_TRANSACTION_TIMEOUT`) and
   `connection_timeout = Some(3600s)` (`DEFAULT_CONNECTION_TIMEOUT`) (CLI accepts `0` to disable),
   and per-connection prepared statements are bounded to `4 MiB` (`MAX_PREPARED_BYTES_PER_CONN`,
   returning `SQLSTATE 53200`) in addition to the 256-statement count limit.

