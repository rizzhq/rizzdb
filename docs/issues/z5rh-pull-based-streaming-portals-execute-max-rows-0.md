---
id: ISS-z5rh
title: "Pull-based streaming portals (Execute max_rows > 0) and embedded rizzdb facade parity"
status: done
priority: P1
milestone: MS-0024
depends: [ISS-r141]
created: 2026-12-23
adrs: [ADR-0112]
closed: 2026-12-24
---

# ISS-z5rh — Pull-based streaming portals (Execute max_rows > 0) and embedded rizzdb facade parity

## Goal

Close the final workspace oracle gap (`server-ops`: `max_rows > 0` streaming portals and embedded
memory bounds in `tools/xtask/src/health.rs`), grounded in `refs/postgres/src/backend/tcop/pquery.c`:

1. **Pull-based resumable portals (`Execute(max_rows > 0)`):**
   - Provide an owned `'static` snapshot (+ frozen `WriteOverlay` read view) reader path in
     `rizzdb-txn` / `rizzdb-exec` so `StoredPortal` holds `Output<'static>` directly for
     `PORTAL_ONE_SELECT`, serving exact `max_rows` slices with `PortalSuspended` without
     materializing the full result set and without premature peek, bounded by a per-connection
     open streaming portal limit.
   - Keep `FillPortalStore` materialization (backed by a spillable/metered batch store) for
     `DML ... RETURNING`, locking `SELECT ... FOR UPDATE/SHARE`, and utility queries.
2. **Embedded `rizzdb` facade parity (`crates/rizzdb/src/lib.rs`):**
   - Wire `QueryMemoryPool`, `statement_timeout`, and `SessionGucs` (`search_path`, `SET`,
     `SET LOCAL`, `RESET`, `SHOW`, `DISCARD`, cancel handle) across `Database` and `Connection`
     (including `bulk_load`, `insert_rows`, and `fts_search`), matching `rizzdb-server` semantics.
3. **Register permanent oracle coverage in `tools/xtask/src/health.rs`** so `cargo xtask health`
   reports `0` oracle gaps across all 13 core subsystems.

## Outcome

- Added demand-driven pull-based [`StreamingPortal`](crates/rizzdb-server/src/protocol/portal_stream.rs)
  (`ADR-0112`) for `Execute(max_rows > 0)` on clean-snapshot `PORTAL_ONE_SELECT` queries using
  `Session::read_at` / `Session::begin_read_only` + `PreparedSql::stream_query` behind a
  `Mutex + Condvar` batch channel (zero `unsafe`, zero new deps, bounded per-connection and
  server-wide caps, exact `max_rows` slicing without premature peek, synchronous `Drop` cleanup).
- Brought embedded `crates/rizzdb/src/lib.rs` to full parity with `rizzdb-server`: wired
  `SessionGucs` (`search_path`, `SET`, `SET LOCAL`, `RESET`, `SHOW`, `DISCARD`) and
  `Connection::cancel_handle()` into every `Statement`; wired `QueryMemoryPool` and
  `statement_timeout` into `Database::{bulk_load_with_mode, insert_rows_with_durability, fts_search}`.
- Closed the final `server-ops` oracle gap in `tools/xtask/src/health.rs` (`0` oracle gaps across
  all 13 core subsystems; `server-ops` `Det-Struct` improved `6.2 → 7.0`, max file `1,246` LOC).
- Verified with `streaming_portal_max_rows_streams_under_tight_memory_budget_and_releases_on_close`,
  `embedded_facade_gucs_search_path_cancel_and_resource_bounds_parity`, exact-boundary
  `Execute(1)` checks in `pgwire_extended.rs`, and full `scripts/check-closeout.py --pre-push`.

