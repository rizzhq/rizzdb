---
id: ISS-6tzv
title: "Drift-free signed MemoryManager, hard global budget cap, and blob metering"
status: done
priority: P1
milestone: MS-0045
created: 2026-12-23
adrs: [ADR-0088]
closed: 2026-12-23
---

# ISS-6tzv — Drift-free signed MemoryManager, hard global budget cap, and blob metering

## Goal

Eliminate `MemorySlot::set` concurrent drift and budget over-commitment in `rizzdb-core` and meter
out-of-row blob reads (`read_blob` / `ReadOnlyOverlayVfs`), grounded in DuckDB
`refs/duckdb/src/storage/buffer/buffer_pool.cpp` and DataFusion `memory_pool/`:

1. Store `used[COUNT]` and `total_used` as signed `AtomicI64` clamped to `>= 0` only on read,
   eliminating `MemorySlot::set` swap-then-saturating-sub drift; add delta methods (`add`/`sub` or
   `adjust`) on `MemorySlot`.
2. Partition `MemoryShares::from_budget` to `<= 100%` (amending `ADR-0088`).
3. Enforce `total_used <= total_budget` in `try_claim_bounded` so concurrent reservations across
   categories cannot exceed the global budget.
4. Meter `read_blob` and `ReadOnlyOverlayVfs` allocations through `MemoryManager`.
5. Close the `core` `Loom/Sh` oracle blind spot in `tools/xtask/src/health.rs` with concurrent
   `MemorySlot` Loom and multi-threaded stress tests proving zero drift and strict global cap
   enforcement.

## Done when

- `MemoryManager` uses signed `AtomicI64` counters with `MemorySlot` delta updates and zero drift
  under concurrent Loom & stress tests.
- `MemoryShares::from_budget` sums to `<= 100%` (with `ADR-0088` amended), `try_claim_bounded`
  enforces `total_used <= total_budget`, and `read_blob` / `ReadOnlyOverlayVfs` are metered.
- `cargo xtask health` shows `0` oracle gaps for `core`.

## Outcome

Delivered as specified with `ADR-0088` amended:
- Switched `MemoryManager::{used, total_used}` and `MemorySlot::current` to signed `AtomicI64`
  (clamped to `>= 0` only on read), eliminated `saturating_sub` drift in `sub_bytes`, and added
  `MemoryManager::adjust_bytes` and `MemorySlot::{add, sub, adjust}` delta methods.
- Partitioned `MemoryShares::from_budget` cleanly across all 7 classes to `<= 100%` (`6/16` Cache,
  `3/16` WriteBuffer, `2/16` IndexDelta, `2/16` Query, `1/16` ResidentMeta, `1/16` TxnSpill,
  `1/16` MaintenanceRecovery).
- Enforced both per-class share and global `total_used <= total_budget` in `try_claim_bounded`
  (preventing negative transient counters from granting phantom headroom, caught during fresh
  concurrency review) with exact signed rollback on contention/cap breach.
- Metered out-of-row blob decode buffers (`read_blob_metered` / `VfsBlobReader::with_memory` wired
  through `RunFiles::with_memory` in `LsmEnv`) and `ReadOnlyOverlayVfs::with_memory` (`OverlayBuf`
  via `MemorySlot`, wired in `verify.rs`).
- Added `cfg(loom)` support to `rizzdb-core` (`LOOM_CRATES`, `ci.yml`, `nightly.yml`), 3 exhaustive
  Loom tests + multi-threaded stress tests, and closed `core`'s `Loom/Sh` oracle gap in
  `tools/xtask/src/health.rs` (`core` oracle gaps `1 → 0`, `Det-Struct 5.5 → 6.1`).
- Verification: `rizzdb-core` Loom tests (`3/3`), `scripts/check-scripts.py` (shellcheck not run),
  and `scripts/check-closeout.py --pre-push` green.
