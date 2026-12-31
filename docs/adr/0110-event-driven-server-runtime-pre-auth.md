# ADR-0110 — Event-driven server runtime, pre-auth CancelRequest fast-path, two-phase SIGTERM drain, and modular protocol layer

- **Status:** accepted
- **Created:** 2026-12-23
- **Amends:** [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0055](0055-server-scram-sha-256-auth-and-safe-default.md), [ADR-0100](0100-atomic-pgwire-framing-poison-on-partial-write.md)
- **Related:** [ADR-0028](0028-counting-allocator-for-rizzdb-memory.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0111](0111-pre-derived-scram-sha-256-plus-verifiers-anti.md), [ADR-0120](0120-server-cgroup-aware-resource-auto-sizing-and.md)

## Context

`rizzdb-server` previously used blocking `TcpListener::accept()` with loopback self-connect wakeups,
per-connection 100 ms `SO_RCVTIMEO` busy-polling on idle sessions, up to 16 short-lived rejector
threads under saturation (dropping `CancelRequest` packets above that cap), a `set_nonblocking`
toggle on `dup()`'d `TcpStream` handles for disconnect checks, an infinite `thread::sleep` loop in
the `rizzdb-server` binary ignoring `SIGTERM`/`SIGINT`, and a 3,250-LOC `protocol.rs` monolith.
These violate [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md) pre-auth isolation, prevent clean Kubernetes `StatefulSet` rolling updates,
and leave `server-ops` below v1 production readiness (`Readiness 4.0`).

## Decision

1. **Event-driven accept, signal, & idle wakeup (`rustix::event::poll` + self-pipe + `signal-hook`):**
   - Preserve [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md) (zero `tokio`, zero proc-macros) and [ADR-0028](0028-counting-allocator-for-rizzdb-memory.md) (`#![deny(unsafe_code)]`)
     by using `rustix::event::poll` (already a workspace dependency) over Unix self-pipes
     (`UnixStream::pair()`) and `signal-hook` (`low_level::pipe::register`) for `SIGTERM`/`SIGINT`.
   - One `rizzdb-reactor` thread polls the shutdown wake pipe, pgwire listener, optional HTTP ops
     listener, and non-blocking pre-auth sockets.
   - Cleartext `CancelRequest` packets (when `!require_tls`) are serviced inline in the reactor
     before `max_connections` / `max_pre_auth_connections` gating, with a dedicated bounded
     fast-lane allowance so slowloris pre-auth saturation cannot block `CancelRequest`. Zero shared
     or engine locks are held across pre-auth I/O or timeouts ([ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md)).
   - Authenticated connections wait for the next message with `poll([tcp_fd, wake_rx], exact_deadline)`
     instead of 100 ms `SO_RCVTIMEO` ticks. Disconnect probing uses `rustix::net::recv` with
     `MSG_PEEK | MSG_DONTWAIT`, never mutating shared `O_NONBLOCK` flags.
2. **Two-phase bounded `SIGTERM` drain & `/readyz`:**
   - Track server lifecycle in `ShutdownPhase` (`Running`, `Draining`, `ShuttingDown`).
   - `/readyz` returns `200 OK` only in `Running` and `503 Service Unavailable` in `Draining` /
     `ShuttingDown`.
   - First `SIGTERM` (or `ServerHandle::shutdown()`) enters `Draining`: rejects new logins with
     `57P01`, wakes and closes idle sessions immediately, and waits up to `--shutdown-drain-secs`
     (default 30 s) for active queries/transactions to finish before escalating to `ShuttingDown`
     (cancelling remaining sessions and cooperative maintenance commands `BACKUP`/`VERIFY`/
     `CHECKPOINT`/`COMPACT`) and calling `Database::close()`. A second `SIGTERM` or `SIGINT`
     escalates immediately to `ShuttingDown`.
3. **Modular `protocol/` layout & connection-boundary panic teardown:**
   - Split `protocol.rs` into `protocol/{mod,session,conn,auth,control,simple,extended}.rs` so
     every production file in `server-ops` stays well under 1,500 LOC.
   - Catch panics at the connection boundary: log the
     panic payload, drop `SessionState` immediately (rolling back any `OwnedTxn`), emit
     `FATAL XX000` only if `!stream.is_broken()`, and close the socket without reusing session state.

## Alternatives considered

- **Adopt `tokio` + async pgwire:** Violates [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md) dependency minimization and requires
  rewriting synchronous `rizzdb-txn` / `rizzdb-exec` boundaries across the workspace.
- **Keep blocking accept + 100 ms `SO_RCVTIMEO`:** Leaves idle CPU wakeups, slowloris/rejector
  thread exhaustion, and ungraceful `SIGTERM` exits unresolved.

## Consequences

- `rizzdb-server` adds `signal-hook` (0.3, zero proc-macros) and enables `rustix` features
  `["event", "net"]` on Unix.
- Rolling restarts in Kubernetes drain cleanly with zero `orphan_file` findings on subsequent
  `rizzdb-server verify --data`, and idle connections consume zero CPU polling ticks.
