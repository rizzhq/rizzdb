---
id: ISS-ra8m
title: "Unified bounded FilePool in rizzdb-log shared across .run and .seg files"
status: done
priority: P1
milestone: MS-0045
depends: [ISS-6tzv]
created: 2026-12-23
adrs: [ADR-0105]
closed: 2026-12-23
---

# ISS-ra8m — Unified bounded FilePool in rizzdb-log shared across .run and .seg files

## Goal

Replace the unbounded `.seg` OS file handles and `RunFiles`'s O(N) eviction scan with one unified
bounded FD pool (`FilePool` in `rizzdb-log`) shared across both `.run` and `.seg` files, following
Pebble `refs/pebble/file_cache.go` and RocksDB `refs/rocksdb/db/table_cache.cc`:

1. Implement a sharded O(1) LRU/CLOCK-Pro `FilePool` in `rizzdb-log` with singleflight reopen on
   miss, evicting idle OS file handles while keeping `SegmentMeta` / reader metadata resident in
   memory.
2. Wire both columnar/LSM `.run` files (replacing `RunFiles`'s linear scan) and derived-index
   `.seg` files through the same engine-wide `FilePool` so total open FDs stay strictly within the
   configured cap.
3. Add unified `.run` + `.seg` FD-cap tests (and update `tools/xtask/src/health.rs` to close the
   `seg-orch` Spill/FD-cap oracle gap).
4. Record the `FilePool` architecture in an ADR.

## Done when

- One shared `FilePool` in `rizzdb-log` bounds open OS handles across `.run` and `.seg` files with
  O(1) lookup/eviction and singleflight reopen.
- Stress/FD-cap tests prove total open `.run` + `.seg` FDs never exceed the configured cap while
  concurrent reads succeed across evictions.

## Outcome

- Implemented unified sharded $O(1)$ LRU [`FilePool`](crates/rizzdb-log/src/file_pool.rs) in
  `rizzdb-log` with singleflight reopen outside locks, panic-safe waiter cleanup, and strict
  per-shard capacity summing to `capacity` (`ADR-0105`).
- Delegated `rizzdb_lsm::RunFiles` to `Arc<FilePool>` and exposed `RunFiles::pool()`.
- Extended `rizzdb_index::segment::cache::SegmentCache` with `file_pool()` and replaced raw
  `Box<dyn VfsReadFile>` handles in `BitmapSegmentReader`, `JsonBitmapSegmentReader`, and
  `FtsSegmentReader` with RAII `SegmentFile` backed by the shared `FilePool` via
  `BlockCacheAdapter`.
- Fresh-agent concurrency review caught and resolved: (1) `forget()` vs in-flight `get()` race,
  (2) transient `open_count > capacity` spike during full-shard eviction, and (3) RAII `Drop` on
  `SegmentFile`.
- Added unit, singleflight, Loom (`loom_singleflight_reopen_and_eviction_respects_capacity`), and
  unified `.run` + `.seg` FD-cap integration tests (`open_run_files.rs`), closing the `seg-orch`
  Spill/FD-cap oracle gap in `tools/xtask/src/health.rs`.
- Verified with `scripts/check-closeout.py --pre-push`.
