---
id: ISS-0sfr
title: "Harden pgwire portal memory, TLS handshake deadline, saturated CancelRequest, COPY lock isolation, and server liveness"
status: planned
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
---

# ISS-0sfr — Harden pgwire portal memory, TLS handshake deadline, saturated CancelRequest, COPY lock isolation, and server liveness

## Goal

Fix all Round 1 independent Red-Team server liveness, protocol resource-bound, and `COPY`
isolation defects structurally:

1. **Budgeted `pgwire` `Bind` portals & bounded session state:** Charge decoded `StoredPortal`
   parameters against `QueryMemoryPool` with a per-connection cap; cap `SessionGucs` string
   lengths and `state.savepoints` count/name size.
2. **Bounded TLS handshake (`ClientStream::upgrade_tls`):** Enforce an overall wall-clock
   deadline and poll `shutdown` so unauthenticated TLS Slowloris cannot exhaust pre-auth slots
   or stall `ServerHandle::shutdown()`.
3. **Always handle `CancelRequest` under saturated `max_connections`:** Dispatch valid
   `CancelRequest` packets even when active connections are at capacity.
4. **Decouple wire `COPY FROM STDIN` network I/O from global `checkpoint_run`:** Never hold
   `checkpoint_run` across client TCP reads or bypass `allow_maintenance = false`; persist
   `CopyRecordParser` scan state across frames for $O(N)$ parsing and meter deferred FK rows.
5. **Polling writes & Slowloris-resistant metrics listener:** Poll `shutdown`/cancel/deadline
   during `ClientStream::write_all` and handle metrics HTTP requests without stalling `/healthz`
   or shutdown.
