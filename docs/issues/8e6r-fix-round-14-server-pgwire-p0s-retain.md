---
id: ISS-8e6r
title: "Fix Round 14 server/pgwire P0s: retain QueryMemoryPool reservation across materialized ResultSet emission, enforce statement_timeout & CancelRequest on wire writes, and poll cancel in COPY fallback"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-8e6r — Fix Round 14 server/pgwire P0s: retain QueryMemoryPool reservation across materialized ResultSet emission, enforce statement_timeout & CancelRequest on wire writes, and poll cancel in COPY fallback

## Goal

Fix the confirmed P0 finding (plus 2 P1s) from Red-Team Round 14 Domain 4 (Server, pgwire, TLS, Auth, COPY & Embedded Facade):

1. **Retain `QueryMemoryPool` reservation across materialized `ResultSet` wire emission (`crates/rizzdb-query/src/budget.rs`, `crates/rizzdb-server/src/protocol.rs`):**
   - Add `QueryMemoryPool::run_keeping` to atomically transfer retained result memory from the active query `Meter` into a `MemoryReservation` before releasing the query scope (zero unmetered gap, zero double-counting).
   - Carry `mem: Option<MemoryReservation>` inside `PortalResult::Rows` so materialized results (Simple Query `RETURNING`, Extended Query non-suspended `Execute`, and suspended portals) remain charged to the shared `QueryMemoryPool` until dropped after wire emission completes.
2. **Enforce `CancelRequest` and `statement_timeout` across all pgwire write/flush paths (`crates/rizzdb-server/src/{wire,protocol}.rs`):**
   - Add `statement_deadline: Option<Instant>` to `ClientStream` and enforce it inside `check_write_abort`, `write_all_checked`, and `flush_inner_checked` so slow-reading clients cannot bypass `statement_timeout` by letting the per-chunk `write_timeout` keep resetting.
   - Upgrade `CancelFlagGuard` to attach both `cancel_flag` and `statement_deadline` across `stream_prepared_select`, `emit_portal_result_all`, and `handle_execute`.
3. **Poll cancellation hook in `COPY FROM STDIN` fallback paths (`crates/rizzdb-txn/src/bulk_load.rs`):**
   - Thread `cancel: Option<&dyn Fn() -> Result<()>>` into `bulk_load_single_txn`, `bulk_load_single_txn_from_version`, `bulk_load_batched`, and `bulk_load_batched_from_version`, polling every 1,024 rows and at every batch boundary.

## Outcome

Fixed the confirmed Round 14 Domain 4 P0 and both P1s structurally:

- **Materialized `ResultSet` memory metering across emission (`crates/rizzdb-query/src/budget.rs`, `crates/rizzdb-server/src/protocol.rs`):** Added `QueryMemoryPool::run_keeping` to atomically transfer retained result bytes from the active `Meter` into a `MemoryReservation` before releasing the query scope (zero unmetered gap, zero double-counting). Moved `mem: Option<MemoryReservation>` directly onto `PortalResult::Rows` (removing redundant `StoredPortal::result_mem`) so Simple Query `RETURNING`, Extended Query non-suspended `Execute`, and suspended portals all keep their `ResultSet` charged to `QueryMemoryPool` until dropped after wire emission completes.
- **`statement_timeout` & `CancelRequest` across wire writes (`crates/rizzdb-server/src/{wire,protocol}.rs`):** Added `statement_deadline: Option<Instant>` to `ClientStream` (preserved across TLS upgrade and enforced in `check_write_abort`, `write_all_checked`, and `flush_inner_checked`), upgraded `CancelFlagGuard` to attach both `cancel_flag` and `statement_deadline`, and wired it across `stream_prepared_select`, `emit_portal_result_all`, and `handle_execute` (sharing a single deadline from execution through emission).
- **`COPY FROM STDIN` fallback cancellation (`crates/rizzdb-txn/src/bulk_load.rs`):** Threaded `cancel: Option<&dyn Fn() -> Result<()>>` into `bulk_load_single_txn`, `bulk_load_single_txn_from_version`, `bulk_load_batched`, and `bulk_load_batched_from_version`, polling every 1,024 rows and at batch boundaries.
- **Verification:** Added permanent regression tests in `crates/rizzdb-query/src/budget.rs`, `crates/rizzdb-txn/tests/fast/bulk_load.rs`, and `crates/rizzdb-server/tests/suite/pgwire_extended.rs`; `scripts/check-closeout.py --pre-push` (1572/1572 passed), `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, and `cargo check -p rizzdb --no-default-features --all-targets` passed cleanly.
- **Friction / suggestions:** none.


