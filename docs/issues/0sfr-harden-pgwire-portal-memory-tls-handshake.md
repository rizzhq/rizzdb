---
id: ISS-0sfr
title: "Harden pgwire portal memory, TLS handshake deadline, saturated CancelRequest, COPY lock isolation, and server liveness"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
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

## Outcome

All Round 1 server liveness, `pgwire` resource-bound, `COPY` lock-isolation, and `wait_index_ready`
race defects are fixed structurally:

- **Metered `Bind` portals & bounded session state (`crates/rizzdb-server/src/protocol.rs`):**
  Tracked decoded `StoredPortal.params_bytes`, enforced `MAX_PORTAL_PARAMS_BYTES_PER_CONN = 16 MiB`,
  reserved decoded parameter bytes in `QueryMemoryPool` (`StoredPortal::_param_mem`, distinct from
  suspended-row `StoredPortal::result_mem`), capped `SessionGucs` string values to 4 KiB, and capped
  transaction savepoints to 256 (with 256-byte name cap).
- **Bounded TLS handshake & polling writes (`crates/rizzdb-server/src/wire.rs`, `protocol.rs`):**
  Updated `ClientStream::upgrade_tls` to drive `complete_io` on 100 ms timeout ticks checking
  `shutdown` and the overall startup wall-clock `deadline`; added `ClientStream::set_write_control` /
  `set_cancel_flag` so slow/wedged peers abort writes promptly on server shutdown, cancellation, or
  overall write timeout.
- **Saturated `CancelRequest` dispatch (`crates/rizzdb-server/src/lib.rs`, `protocol.rs`):**
  Updated `reject_too_many_connections` to service valid `CancelRequest` packets (including over TLS
  when configured) even when `max_connections` is full, only counting `connections_rejected` and
  returning SQLSTATE `53300` for `Startup` logins.
- **Decoupled `COPY` bulk-load staging & $O(N)$ parser (`crates/rizzdb-txn/src/bulk_load.rs`,
  `crates/rizzdb-server/src/copy.rs`):** Moved `lsm.bulk_load_write` completely outside
  `checkpoint_run` and deferred `checkpoint_flushing()` until non-empty staging completes; buffered
  a small wire `COPY` prefix (4,096 rows / 1 MiB) through normal transactions so empty/small `COPY`
  streams never trigger checkpoints; persisted `scan_offset` and `csv_in_quotes` in
  `CopyRecordParser` for $O(N)$ chunked framing; and charged exact `estimate_row_bytes` for
  self-referencing FK deferred rows.
- **Slowloris-resistant metrics listener (`crates/rizzdb-server/src/lib.rs`):** Handled metrics HTTP
  requests on bounded worker threads (`MAX_CONCURRENT_METRICS = 16`, joined on shutdown) with 100 ms
  socket timeout ticks checking `shutdown` and a 2 s total deadline.
- **`wait_index_ready` failure race (`crates/rizzdb-txn/src/build.rs`):** Checked `build_failures`
  before `catalog.index_def` (and re-checked on `UnknownIndex`) so a background `UniqueViolation`
  cleanup drop never masks SQLSTATE `23505` with `42704`.

Verified with `pgwire_portal_params_budget_guc_savepoint_and_saturated_cancel`,
`pgwire_metrics_slowloris_and_copy_nonblocking_checkpoint_and_chunked_csv`, and
`scripts/check-closeout.py --pre-push` (1,514/1,514 tests passing).

