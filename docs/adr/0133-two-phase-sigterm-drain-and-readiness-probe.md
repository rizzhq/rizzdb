# ADR-0133 — Two-phase bounded `SIGTERM` drain and `/readyz` readiness contract

- **Status:** accepted
- **Created:** 2026-12-23
- **Related:** [ADR-0110](0110-event-driven-server-runtime-pre-auth.md)

## Context

Terminating `rizzdb-server` abruptly on `SIGTERM` aborts active client transactions, leaves
load-balancer health checks racing shutdown, and can strand unreferenced files that trigger
subsequent offline verification noise during rolling restarts in container orchestrators such as
Kubernetes `StatefulSet`.

## Decision

Model server shutdown as an explicit three-state `ShutdownPhase` (`Running`, `Draining`,
`ShuttingDown`) coupled to `/readyz` and bounded by `--shutdown-drain-secs` (default 30 s):

1. **`/readyz` contract:** Returns `200 OK` exclusively in `Running` and `503 Service Unavailable`
   in `Draining` and `ShuttingDown`, allowing load balancers to stop routing new connections
   immediately.
2. **Stage 1 — `Draining` (first `SIGTERM` or `ServerHandle::shutdown()`):** Rejects new logins
   with `SQLSTATE 57P01`, wakes and closes idle sessions immediately, and waits up to
   `--shutdown-drain-secs` for active queries and transactions to finish cleanly.
3. **Stage 2 — `ShuttingDown` (drain deadline expiry, second `SIGTERM`, or `SIGINT`):** Cancels
   remaining active sessions and cooperative maintenance operations (`BACKUP`, `VERIFY`,
   `CHECKPOINT`, `COMPACT`), closes the engine via `Database::close()`, and exits cleanly.

## Alternatives considered

- **Immediate cancellation on first `SIGTERM`:** Breaks in-flight short transactions during routine
  rolling upgrades despite graceful orchestrator termination periods.
- **Unbounded wait for active clients:** Allows a single stuck or long-running session to stall
  shutdown until `SIGKILL`, bypassing clean `Database::close()`.

## Consequences

- Rolling restarts drain active transactions gracefully with zero orphan-file findings on
  subsequent `rizzdb-server verify --data`.
- Operators retain deterministic escalation via `--shutdown-drain-secs` or a second `SIGTERM` /
  `SIGINT`.

*Current specification:* [Server & Security](../internals/server-and-security.md).
