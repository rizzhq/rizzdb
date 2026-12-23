---
id: MS-0024
title: "Production hosted-server ops and decoupled cloud demo"
status: planned
created: 2026-12-11
---

# MS-0024 — Production hosted-server ops and decoupled cloud demo

## Goal

Prove RizzDB's hosted-server positioning ([positioning.md](../positioning.md)) as both a live demo
and a **reusable production deployment blueprint** ("CloudNativePG guarantees and UX inside one
zero-sidecar binary"):

- Rewrite the `rizzdb-server` connection runtime and `protocol.rs` monolith (`server-ops` cut in
  [`readiness-rubric.md`](../readiness-rubric.md)), grounded in `refs/postgres`, `refs/cockroach`,
  and `refs/pgwire` (preserving `ADR-0050` minimal deps / zero `tokio` and `unsafe_code = "deny"`):
  - **Event-driven accept, signal, & idle wakeup (`rustix::event::poll` + self-pipe +
    `signal-hook`):** one reactor thread polling signal pipe, shutdown pipe, pgwire/metrics
    listeners, and non-blocking pre-auth / `CancelRequest` demux (immune to `max_connections` and
    pre-auth slowloris saturation); replace per-session 100 ms `SO_RCVTIMEO` busy-polling with
    `poll([tcp_fd, shutdown_pipe_rd], exact_deadline)`. Enforce `ADR-0105` pre-auth isolation (no
    shared/engine locks held across pre-auth I/O or timeouts, bounded pre-auth memory/concurrency,
    adversarial pre-auth tests covering slowloris and timed `CancelRequest` during handshake, and
    a dedicated adversarial trust-boundary review before close).
  - **Cockroach-style two-phase bounded `SIGTERM` drain:** flip `/readyz` to `503`, reject new
    logins with `57P01`, close idle connections immediately, allow active queries/txns up to
    `--shutdown-drain-secs`, then cancel/rollback remaining sessions (including cooperative
    cancellation in `BACKUP`/`VERIFY`/`CHECKPOINT`/`COMPACT`) and close `Database`; escalate to
    immediate fast shutdown on second `SIGTERM` or `SIGINT`.
  - **Hardened `SCRAM-SHA-256` & `SCRAM-SHA-256-PLUS`:** pre-derive `(salt, iterations, StoredKey,
    ServerKey)` once at startup (no per-login PBKDF2 DoS), deterministic anti-enumeration mock salt
    for unknown users, RFC 5929 `tls-server-end-point` channel binding with GS2 `y` downgrade
    rejection over TLS, metered wire frames/`Bind` params, and timed `Parse`/`Describe`.
  - **Pull-based resumable portals (`Execute(max_rows > 0)`):** owned `'static` snapshot (+ frozen
    write-overlay) reader in `rizzdb-exec` so `StoredPortal` holds `Output<'static>` directly for
    `PORTAL_ONE_SELECT` (matching PG `nprocessed == max_rows => PortalSuspended` without premature
    peek, bounded open streaming portals per conn), while `DML ... RETURNING` and locking `SELECT`
    complete into a spillable batch store (`FillPortalStore` pattern).
  - **Connection-boundary panic teardown & embedded parity:** catch panics at connection teardown
    (drop `SessionState` to roll back `OwnedTxn`, emit `FATAL` `XX000` if not mid-frame, close
    socket — never reuse `&mut SessionState`), and bring embedded `rizzdb` facade to full
    `QueryMemoryPool`/`statement_timeout`/`SessionGucs` parity with `rizzdb-server`;
- Native server ops in `rizzdb-server`: HTTP `/healthz`/`/readyz` probes, Prometheus `/metrics`,
  graceful `SIGTERM` drain, production non-root `Dockerfile`, and object-storage-first GCS/S3
  backup + bootstrap/restore (`ISS-g798`);
- Enforce the honest Snapshot Isolation contract across all `pgwire` startup parameters, `options`,
  and `SET` / `BEGIN` surfaces so unsupported isolation levels (including `SERIALIZABLE`) and
  `READ ONLY` mode are never silently downgraded (`ISS-dgmp`);
- Park background index coverage waits instead of spinning CPU (`ISS-0077`) and keep debug-build
  connection threads within stack bounds at the parser's depth limits (`ISS-0x2n`);
- Decouple `demo-shop` web service and OTel onto standalone `rizzdb-server` over `pgwire` using
  standard PostgreSQL connection pooling (`ISS-gax7`, after `ISS-2wpb` and `ISS-e62k`), shipping
  two official blueprints from the same image: `deploy/compose/` (single-node VM/local) and
  `deploy/k8s/` (`StatefulSet` + PVC + `rizzdb-rw` Service + `PodDisruptionBudget` + `CronJob`
  backup + stateless multi-replica `demo-shop` Deployment);
- Deploy live `demo.rizzdb.com` on a cost-efficient single GCE VM running `k3s` + `pd-ssd` +
  automatic TLS (~$20/mo) using the exact `deploy/k8s/` manifests, and validate portability on a
  managed Kubernetes cluster (e.g., ephemeral GKE smoke test) (`ISS-c30j`);
- Add concise operational server documentation (`docs/server.md` — CLI flags, `SCRAM-SHA-256`/TLS,
  probes, timeouts and memory limits, `/metrics`, backup/restore, and maintenance commands) once the
  `MS-0024` server ops surface lands.

Exit criteria and a protocol are set with the user before the milestone becomes active.
