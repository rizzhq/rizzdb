# ADR-0110 — Event-driven `rustix::poll` server runtime and pre-auth `CancelRequest` fast-lane

- **Status:** accepted
- **Created:** 2026-12-23
- **Related:** [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md), [ADR-0133](0133-two-phase-sigterm-drain-and-readiness-probe.md), [ADR-0135](0135-pgwire-default-and-multi-protocol-server.md)

## Context

Blocking `TcpListener::accept()` with loopback self-connect wakeups, 100 ms `SO_RCVTIMEO` idle
polling, short-lived rejector threads, and shared-descriptor `O_NONBLOCK` toggles wasted idle CPU
and allowed slowloris pre-auth saturation to drop `CancelRequest` packets, violating
[ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md) pre-auth isolation. At the same
time, [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md) keeps the workspace free
of heavy async runtimes and proc-macro graphs.

## Decision

Run `rizzdb-server`'s network front door on a single-threaded `rustix::event::poll` reactor backed
by Unix self-pipes and `signal-hook`, keeping authenticated session execution synchronous per
connection:

- **Single `rizzdb-reactor` thread:** Multiplexes the shutdown wake pipe, `pgwire` listener,
  optional HTTP ops listener, and non-blocking pre-auth sockets without spawning threads for
  unauthenticated peers.
- **Inline pre-auth `CancelRequest` fast-lane:** Cleartext `CancelRequest` frames are serviced
  inline in the reactor under a dedicated bounded fast-lane before `max_connections` /
  `max_pre_auth_connections` gating, with zero engine locks held across pre-auth I/O.
- **Zero-tick idle waits and safe disconnect probes:** Authenticated sessions sleep in
  `poll([tcp_fd, wake_rx], exact_deadline)` and probe peer disconnects via
  `rustix::net::recv(..., MSG_PEEK | MSG_DONTWAIT)` without mutating socket blocking flags.

## Alternatives considered

- **Adopt `tokio` + async `pgwire`:** Pulls in a large async/proc-macro dependency tree
  (conflicting with [ADR-0050](0050-minimal-runtime-dependency-surface-and-optional.md)) and forces
  async coloring across synchronous `rizzdb-txn` / `rizzdb-exec` boundaries.
- **Keep blocking accept + `SO_RCVTIMEO` loops:** Leaves idle CPU burn, rejector-thread exhaustion,
  and pre-auth `CancelRequest` starvation unresolved.

## Consequences

- `rizzdb-server` adds only `signal-hook` (zero proc-macros) plus `rustix` `["event", "net"]` on
  Unix, preserving `#![deny(unsafe_code)]`.
- Idle connections consume zero polling ticks, and pre-auth slowloris floods cannot starve
  in-flight query cancellation.

*Current specification:* [Server & Security](../internals/server-and-security.md).
