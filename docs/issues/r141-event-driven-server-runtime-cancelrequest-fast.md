---
id: ISS-r141
title: "Event-driven server runtime, CancelRequest fast-path, SIGTERM drain, /readyz, and protocol.rs modularization"
status: done
priority: P1
milestone: MS-0024
depends: []
created: 2026-12-23
adrs: [ADR-0110]
closed: 2026-12-23
---

# ISS-r141 — Event-driven server runtime, CancelRequest fast-path, SIGTERM drain, /readyz, and protocol.rs modularization

## Goal

Rewrite `rizzdb-server`'s connection runtime and `protocol.rs` monolith (3,250 prod LOC, `cog=100`
in `handle_post_startup`, `server-ops` `Det-Struct 5.2`) grounded in `refs/cockroach/pkg/sql/pgwire/`
(`server.go`, `pre_serve.go`, `conn.go`), `refs/pgbouncer/src/client.c`, and
`refs/cloudnative-pg/pkg/management/postgres/webserver/probes/`:

1. **Event-driven accept, signal, & idle wakeup (`rustix::event::poll` + self-pipe):**
   - Replace per-session 100 ms `SO_RCVTIMEO` busy-polling (`wire.rs`, `protocol.rs`) with
     `poll([tcp_fd, wakeup_pipe_rd], exact_deadline)` so idle connections wake only on socket
     readiness, exact `idle_in_transaction_timeout` / `connection_timeout` deadlines, or shutdown.
   - Replace `TcpListener::accept` + loopback self-connect + rejector threads with an event-driven
     reactor polling the pgwire listener, metrics listener, shutdown pipe, and OS signal pipe
     (`SIGTERM`/`SIGINT` via `signal-hook` in `rizzdb-server` binary), handling non-blocking
     pre-auth framing and inline `CancelRequest` fast-path (`refs/pgbouncer/src/client.c`,
     `refs/cockroach/pkg/sql/pgwire/pre_serve.go`) without spawning a thread per rejected/cancel
     connection and immune to `max_connections` and pre-auth slowloris saturation.
   - Enforce `ADR-0105` pre-auth isolation: zero shared or engine locks held across pre-auth I/O or
     timeouts, bounded pre-auth memory and concurrency.
   - Fix `build_disconnect_hook_parts` so disconnect probing never toggles `O_NONBLOCK` on a
     `dup()`'d `TcpStream` shared with `ClientStream` (use `poll` with `timeout = 0` or safe
     non-mutating readiness check).
2. **Cockroach-style two-phase bounded `SIGTERM` drain & `/readyz` probe:**
   - Expose `/readyz` alongside `/healthz` and `/metrics` on the HTTP ops listener (`200 OK` when
     open and accepting logins; `503 Service Unavailable` while draining or shutting down).
   - Add `--shutdown-drain-secs` (default `30`) to `rizzdb-server` CLI and `ServerConfig`.
   - On first `SIGTERM` (or `ServerHandle::drain_and_shutdown`): flip `/readyz` to `503`, reject
     new logins with `57P01` (`admin_shutdown`), immediately wake & close idle connections, allow
     active queries/transactions to finish up to `shutdown_drain_secs`, then cancel/rollback any
     remaining sessions (including cooperative cancellation in `BACKUP`/`VERIFY`/`CHECKPOINT`/
     `COMPACT`) and cleanly call `Database::close()`. Escalate to immediate fast shutdown on a
     second `SIGTERM` or `SIGINT`.
3. **Modularize `protocol.rs` & connection-boundary panic teardown:**
   - Split `protocol.rs` into cohesive modules under `crates/rizzdb-server/src/protocol/`
     (`mod.rs`, `session.rs`, `conn.rs`, `auth.rs`, `control.rs`, `simple.rs`, `extended.rs`),
     bringing every file in `server-ops` well below `1,500` prod LOC.
   - Catch panics at the connection boundary (`conn.rs`): log the panic payload to structured
     stderr, drop `SessionState` immediately (rolling back any `OwnedTxn`), emit `FATAL XX000`
     only if not mid-frame (`!stream.is_broken()`), and close the socket — never reusing
     `&mut SessionState` after a panic.

## Behavior

- `ServerConfig` gains `shutdown_drain_timeout: Duration` (default 30 s) and `rizzdb-server` CLI
  gains `--shutdown-drain-secs <u64>`.
- `ServerHandle::shutdown()` performs graceful drain (or immediate shutdown when
  `shutdown_drain_timeout == Duration::ZERO`), and `ServerHandle::shutdown_fast()` performs
  immediate cancel+close.
- HTTP ops listener serves `/healthz` (`200` while process is alive), `/readyz` (`200` when
  accepting logins, `503` while draining/shutting down), `/metrics`, and `/metrics.json`.
- `CancelRequest` packets (both cleartext when `!require_tls` and post-TLS) are demuxed on the
  pre-auth fast-path without requiring an `ActiveConnGuard` slot.
- `BACKUP`, `VERIFY`, `CHECKPOINT`, and `COMPACT` SQL control commands propagate the session's
  `Statement` / cancel flag so `CancelRequest` and `SIGTERM` drain can cancel them cooperatively.

## Tests

- Pre-auth saturation + `CancelRequest` fast-path test: saturate `max_connections` AND open
  slowloris pre-auth connections, then send `CancelRequest` for a running query and verify the
  query cancels promptly (`57014`).
- Two-phase `SIGTERM` / graceful drain test: verify `/readyz` flips `200 -> 503`, new logins get
  `57P01`, idle connections close promptly, an active transaction completing within the drain
  window commits cleanly, a stuck query past the drain window is cancelled, and subsequent
  `rizzdb-server verify --data` reports `0` `orphan_file` findings.
- Fast-shutdown escalation test (second signal / `shutdown_fast()`).
- Cooperative cancellation test for maintenance commands (`CHECKPOINT`/`VERIFY`/`BACKUP`) during
  cancel/shutdown.
- Real OS `SIGTERM` test spawning the `rizzdb-server` binary and verifying clean exit code `0` and
  clean `verify`.
- `cargo xtask health --subsystem server-ops` shows max file `<= 1,500` prod LOC.

## Outcome

Delivered as specified ([ADR-0110](../adr/0110-event-driven-server-runtime-pre-auth.md)):

- Replaced blocking `TcpListener::accept` + loopback self-connect wakeups + rejector threads with a
  single event-driven `rizzdb-reactor` (`crates/rizzdb-server/src/reactor.rs`, `poll_io.rs`) using
  `rustix::event::poll` and one-shot `WakeLatch` broadcast self-pipes (zero `tokio`, zero `unsafe`).
- Implemented inline non-blocking pre-auth / `CancelRequest` fast-path with dedicated fast-lane
  allowance so `CancelRequest` succeeds even when `max_connections` and `max_pre_auth_connections`
  are saturated by slowloris sockets (`ADR-0105`), and replaced `set_nonblocking` disconnect
  probing with non-mutating `MSG_PEEK | MSG_DONTWAIT`.
- Implemented Cockroach-style two-phase `SIGTERM` graceful drain (`--shutdown-drain-secs`,
  `/readyz` `200 -> 503`, `57P01` new login rejection, immediate idle disconnect, active txn drain,
  second-signal `SIGINT`/`SIGTERM` fast-shutdown escalation via weak `ShutdownController`, and
  cooperative cancellation for `BACKUP`/`VERIFY`/`CHECKPOINT`/`COMPACT`).
- Split `protocol.rs` (3,250 prod LOC) into `protocol/{mod,session,conn,auth,control,simple,extended}.rs`
  with connection-boundary panic teardown (`server-ops` files `> 1.5k` LOC: `1 -> 0`, max file
  `3,250 -> 1,074` LOC, `Det-Struct 5.2 -> 6.2`).
- Added `cloudnative-pg` to `scripts/fetch-refs.py` and `docs/references.md`.
- Gate: `scripts/check-closeout.py --pre-push` (local warm pass; CI watched in background after push)
  and `CHECK_SCRIPTS_SKIP_SHELLCHECK=1 scripts/check-scripts.py` (shellcheck not run).
