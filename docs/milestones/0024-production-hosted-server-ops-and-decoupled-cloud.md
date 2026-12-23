---
id: MS-0024
title: "Production hosted-server ops and decoupled cloud demo"
status: active
created: 2026-12-11
activated: 2026-12-23
---

# MS-0024 — Production hosted-server ops and decoupled cloud demo

## Goal

Prove RizzDB's hosted-server positioning ([positioning.md](../positioning.md)) as both a live demo
and a **reusable production deployment blueprint** ("CloudNativePG guarantees and UX inside one
zero-sidecar binary"):

- Rewrite the `rizzdb-server` connection runtime and `protocol.rs` monolith (`server-ops` cut in
  [`readiness-rubric.md`](../readiness-rubric.md)), grounded in `refs/postgres`, `refs/cockroach`,
  `refs/pgbouncer`, and `refs/cloudnative-pg` (preserving `ADR-0050` minimal deps / zero `tokio`
  and `unsafe_code = "deny"`):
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

## Exit criteria

- **EC-1 (`server-ops` readiness & modularity):** `cargo xtask health --subsystem server-ops`
  reports `0` oracle gaps (0 oracle gaps workspace-wide), max production file in `server-ops`
  `<= 1,500` LOC, `Det-Struct >= 7.0`, and BARS `Readiness >= 7.0` / `Health >= 7.0` (all 13 core
  subsystems at v1 production baseline).
- **EC-2 (Runtime, `SIGTERM` drain & `ADR-0105` pre-auth isolation):** Over-the-wire integration
  tests prove: (a) `CancelRequest` cancels an active query even when `max_connections` and pre-auth
  slots are saturated by slowloris clients, (b) `SIGTERM` flips `/readyz` to `503`, rejects new
  logins with `57P01`, drains active queries/txns up to `--shutdown-drain-secs`, cancels remaining
  operations (including `BACKUP`/`VERIFY`/`CHECKPOINT`/`COMPACT`), and closes `Database` cleanly
  with `0` `orphan_file` findings on subsequent `rizzdb-server verify --data`, and (c) one blind
  adversarial trust-boundary review finds zero unfixed P0/P1 defects.
- **EC-3 (SCRAM-PLUS, streaming portals & embedded parity):** `SCRAM-SHA-256-PLUS`
  (`tls-server-end-point`), GS2 `y` downgrade rejection, deterministic `mock_scram_secret`, and
  zero-PBKDF2 login are verified by tests; `Execute(max_rows > 0)` on `PORTAL_ONE_SELECT` streams
  via `Output<'static>` in bounded memory under `QueryMemoryPool` with exact `PortalSuspended`
  semantics; embedded `rizzdb` achieves `QueryMemoryPool`/`statement_timeout`/`SessionGucs` parity.
- **EC-4 (Isolation contract, parking wait & debug stack):** `ISS-dgmp`, `ISS-0077`, and `ISS-0x2n`
  are verified over `pgwire` (including debug-build parser depth limits).
- **EC-5 (Container, backup/restore & decoupled blueprints):** Non-root digest-pinned
  `rizzdb-server` image, `deploy/compose/`, and `deploy/k8s/` run end-to-end (stateless `demo-shop`
  talking to `rizzdb-server` over `pgwire` + TLS + SCRAM, Playwright walkthrough with `0`
  console/page errors), cold restore from object storage passes with `0` data loss, and
  `docs/server.md` documents the operational surface.
- **EC-6 (Live GCP deploy & GKE portability — `ISS-c30j`):** `demo.rizzdb.com` runs on GCE `k3s` +
  `pd-ssd` from `deploy/k8s/`, ephemeral GKE smoke passes and is torn down, and live rolling
  restart + GCS restore drills pass (subject to user spend approval before provisioning).
- **EC-7 (CI / nightly gate):** Full `nightly.yml` green on the milestone-closing commit.

## Protocol

- **Structural health:** `cargo xtask health --json` and `cargo xtask health --subsystem server-ops`
  baseline vs. post-milestone comparison.
- **Wire & ops verification:** Real TCP/TLS integration suites in `crates/rizzdb-server/tests/`
  under `scripts/check-closeout.py --pre-push` plus `nightly.yml` (`pg-drivers`, `pg-compat`,
  `orm-compat`, `blackbox`, `fuzz-smoke`).
- **Adversarial security review:** One fresh read-only agent inspecting `ADR-0105` trust boundaries
  (pre-auth reactor, `CancelRequest`, `SCRAM-PLUS`, `SIGTERM` drain, portals, HTTP probes).
- **Blueprints & live drills:** Local Docker Compose + Playwright browser walkthrough (`0` console/
  page errors), followed by `ISS-c30j` on GCP project `jsedlacek-nexdb-bench`.

## Scope

In scope: `ISS-r141`, `ISS-ngyx`, `ISS-z5rh`, `ISS-dgmp`, `ISS-0077`, `ISS-0x2n`, `ISS-g798`,
`ISS-gax7`, `ISS-c30j`. Out of scope: multi-node replication / PITR (`MS-0025`), multi-user RBAC
roles, SSI (`ISS-0023`), and analytical scaling (`MS-0010`).
