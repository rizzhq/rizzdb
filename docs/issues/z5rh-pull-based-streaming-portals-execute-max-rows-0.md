---
id: ISS-z5rh
title: "Pull-based streaming portals (Execute max_rows > 0) and embedded rizzdb facade parity"
status: planned
priority: P1
milestone: MS-0024
depends: [ISS-r141]
created: 2026-12-23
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
