---
id: ISS-gb38
title: "One memory manager with fixed shares"
status: done
priority: P1
milestone: MS-0041
depends: []
created: 2026-12-15
adrs: [ADR-0088]
closed: 2026-12-18
---

# ISS-gb38 — One memory manager with fixed shares

## Goal

Resident structures that exceed their share shrink the block cache and write buffer, and the run-metadata budget is reported but not enforced. Introduce one memory manager with fixed shares for block cache, write buffers, index deltas and the query pool, with back-pressure or an error at a share's cap.

## Behavior

- **`MemoryShares` & `MemoryClass::IndexDelta` (`rizzdb-core`):**
  - `MemoryManager` partitions `total_budget` into fixed per-component shares (`MemoryShares`):
    - `Cache` (`BlockCache` + `RowCache`): default `total / 2` (50%),
    - `WriteBuffer` (LSM active/frozen memtables, `KeyLog`, backfill sort buffers): default `total / 4` (25%),
    - `IndexDelta` (bitmap, JSON bitmap, and FTS active/frozen deltas): default `total / 8` (12.5%),
    - `Query` (`QueryMemoryPool` statements, portals, `COPY`, metered row locks): default `total / 8` (12.5%; overridden when `DatabaseConfig::query_memory_limit` is set),
    - Auxiliary shares (`ResidentMeta`, `TxnSpill`, `MaintenanceRecovery`) carry their own explicit caps for reporting, `try_reserve`/`reserve_hard`, and back-pressure.
  - **No cross-component overage absorption:** `cache_target` and `effective_write_buffer` never shrink below their fixed shares due to usage in `ResidentMeta`, `Query`, `TxnSpill`, `IndexDelta`, or `MaintenanceRecovery`. `try_claim_bounded`, `try_reserve`, and `reserve_hard` enforce the requested class's own fixed share atomically via CAS.
  - `MemorySnapshot` and Prometheus/JSON metrics expose each class's fixed `share` alongside live `used` and `peak`.
- **Unified `IndexDelta` accounting & back-pressure (`rizzdb-txn`):**
  - `BitmapSegmentStore`, `JsonBitmapStore`, and `FtsStore` each report their live delta bytes (`active + frozen`) exclusively to `MemoryClass::IndexDelta` via `MemorySlot` (eliminating double-counting into `WriteBuffer` and `ResidentMeta`); non-delta segment directories report to `ResidentMeta`.
  - When `IndexDelta` exceeds 75% of its fixed share, `admit_storage` applies proportional writer slowdown, freezes the largest active index delta if none is frozen, and wakes its `TaskName::Index` worker.
  - When `IndexDelta` exceeds 100% of its fixed share, `admit_storage` enters `Stall::IndexDelta` back-pressure (freezing and flushing the largest index delta via background worker or inline help when manual/dead, failing with `WriteStalled` at `stall_timeout`).
- **`ResidentMeta` enforcement (`rizzdb-txn`):**
  - `ResidentMeta` has an explicit fixed share reported in metrics; overage triggers eager `ConflictTable` pruning and eager L0 compaction back-pressure without shrinking `BlockCache`, `RowCache`, or `WriteBuffer`.
- **`QueryMemoryPool` (`rizzdb-query`, `rizzdb`, `rizzdb-server`):**
  - `QueryMemoryPool::with_manager` enforces `min(pool.limit, manager.share(MemoryClass::Query))` independently of other classes and fails with `MemoryBudgetExceeded` at the share cap without evicting `BlockCache`.

## Tests

- Unit tests in `rizzdb-core::memory`: fixed share isolation (`cache_target` and `effective_write_buffer` stay fixed under `ResidentMeta`/`Query`/`IndexDelta` pressure), per-class atomic `try_reserve` / `reserve_hard` cap enforcement, `MemorySnapshot::share`, custom `MemoryShares`.
- Unit tests in `rizzdb-query::budget`: `QueryMemoryPool::with_manager` enforces `MemoryClass::Query` share independently without shrinking `Cache` or being starved by `WriteBuffer`/`ResidentMeta`.
- Integration tests in `rizzdb-txn/tests/fast/storage_policy.rs`:
  - `ResidentMeta` pressure does not evict `BlockCache` or shrink `WriteBuffer`; `ConflictTable` prunes against `ResidentMeta` share.
  - Multi-index delta pressure (`BitmapSegmentStore` + `JsonBitmapStore` + `FtsStore`) accounts accurately in `MemoryClass::IndexDelta` without double-counting, triggers `Stall::IndexDelta` back-pressure/help flush at the share cap, and frees delta bytes cleanly.
  - Multi-table `Stall::Budget` rotation works cleanly against fixed `WriteBuffer` share.
- Existing `chunked_memory_bound`, `session_and_metrics`, `rizzdb-server`, and `--pre-push` suites pass.

## Outcome

Delivered as specified (ADR-0088 amended in the same commit):

- `rizzdb-core::memory`: added `MemoryClass::IndexDelta` and `MemoryShares` (`50%` `Cache`, `25%` `WriteBuffer`, `12.5%` `IndexDelta`, `12.5%` `Query`, plus explicit auxiliary shares for `ResidentMeta`, `TxnSpill`, `MaintenanceRecovery`). Removed cross-component overage shrinking from `cache_target`, `effective_write_buffer`, and `reclaim_if_pressured`; `try_claim_bounded`, `try_reserve`, and `reserve_hard` now enforce each class's own fixed share atomically via CAS. `MemorySnapshot` and Prometheus `rizzdb_memory_share_bytes` expose fixed per-class shares.
- `rizzdb-txn`: wired `BitmapSegmentStore`, `JsonBitmapStore`, and `FtsStore` exclusively to `MemoryClass::IndexDelta` (eliminating double-counting into `WriteBuffer` and `ResidentMeta`), separated `index_meta_bytes` into `ResidentMeta`, added `Stall::IndexDelta` slowdown/stall/freeze/inline-help back-pressure (skipping `io_lock`-held indexes on re-entrant checkpoint hooks), scaled `ConflictTable` eager pruning against `ResidentMeta`'s fixed share, and added `EngineConfig::memory_shares`.
- `rizzdb-query`, `rizzdb`, `rizzdb-server`: `QueryMemoryPool::with_manager` enforces `min(pool.limit, manager.share(MemoryClass::Query))` independently without evicting `BlockCache`, and `DatabaseConfig::query_memory_limit` / `--query-memory-limit-mb` propagate into `EngineConfig::memory_shares`.
- Gate: local `scripts/check-closeout.py --pre-push` (14/14 green; 1,519/1,519 `ci` tests + 9/9 `rizzdb-bench` fast tests) and `rizzdb-txn::chunked_memory_bound` passed (`compat-smoke` skipped locally without PostgreSQL 19; verified by push CI).
