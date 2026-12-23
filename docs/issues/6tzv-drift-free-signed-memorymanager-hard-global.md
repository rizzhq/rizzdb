---
id: ISS-6tzv
title: "Drift-free signed MemoryManager, hard global budget cap, and blob metering"
status: planned
priority: P1
milestone: MS-0045
created: 2026-12-23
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
