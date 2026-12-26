---
id: IS-4y0p
title: "Route FTS build, online verify, staged unique index, txn spill, and VfsBlobReader through MemoryManager and FilePool"
status: done
priority: P1
milestone: MS-0049
depends: []
created: 2026-12-25
adrs: [ADR-0106]
closed: 2026-12-26
---

# IS-4y0p — Route FTS build, online verify, staged unique index, txn spill, and VfsBlobReader through MemoryManager and FilePool

## Goal

Eliminate the remaining `MemoryManager`, `FilePool`, and cancellation bypasses across `seg-orch`,
`txn-core`, and `log` ([`2026-12-25-bars-baseline.md`](../reviews/2026-12-25-bars-baseline.md),
Findings #5, #10, #12):

1. **`seg-orch` (Finding #5):** Route parallel FTS base builds (`crates/rizzdb-txn/src/fts.rs:564-565`)
   and derived `.seg` base builders through `MemoryManager` (`MemoryClass::MaintenanceRecovery` via
   `ConsumerGuard`/`fair_budget`), replace the throwaway per-blob `MemoryManager::new(256 MiB)` in
   `crates/rizzdb-txn/src/verify/cross.rs:255` with the engine's `MemoryManager`, and add a
   tight-budget `StatsAlloc` test for derived/FTS base builds.
2. **`txn-core` (Finding #10):** Meter `staged_unique_existing` in `crates/rizzdb-txn/src/txn/ddl.rs:803-890`
   through `MemoryManager` (`TxnSpill`) with `check_cancel()` in the full-table scan loop, and
   route `crates/rizzdb-txn/src/txn/spill.rs` read handles through `FilePool` (or a shared engine
   spill-FD budget) with concurrent multi-txn spill/unique-index budget tests.
3. **`log` (Finding #12):** Route `VfsBlobReader` (`crates/rizzdb-log/src/blob.rs:489,654-658`)
   through `FilePool`, length-check `read_at` slices before indexing (`blob.rs:333,369,503,554`),
   and guard `StdVfs` `ReadPool` (`vfs.rs:752-776`) against worker unwind deadlocks.

## References

- `docs/records/reviews/2026-12-25-bars-baseline.md` (Findings #5, #10, #12).
- `refs/rocksdb/db/blob/blob_file_cache.cc` (shared bounded blob file cache design).

## Outcome

Eliminated the remaining `MemoryManager`, `FilePool`, and cancellation bypasses across `seg-orch`,
`txn-core`, and `log`, and amended `ADR-0106`:

1. **`log` (Finding #12):**
   - Generalized `FilePool` (`crates/rizzdb-log/src/file_pool.rs`) keys to
     `Typed { id, kind } | Named(Arc<str>)` with `get_unverified_len`, `get_named`, and
     `forget_named`.
   - Routed `VfsBlobReader` (`crates/rizzdb-log/src/blob.rs`) through `Arc<FilePool>` shared with
     `RunFiles::pool()` (`crates/rizzdb-lsm/src/files.rs`), wired `file_pool.forget(id, FileKind::Blob)`
     before removal in `StagedBlobs`, `gc_blobs`, and `BulkFileGuard`, and replaced raw
     `read_at`/`read_into` slice indexing with `read_exact_at`/`read_exact_into` returning
     `Error::CheckpointCorrupted` on short reads.
   - Wrapped `self.work.read_one(i)` in `std::panic::catch_unwind` inside `StdVfs` `ReadBatch::work`
     (`crates/rizzdb-log/src/vfs.rs`) so panicking worker reads return `Error::Io` without
     deadlocking callers or killing `rizzdb-pread-*` threads.
   - Added unit tests `blob_reader_uses_file_pool_and_rejects_short_reads` and
     `read_pool_worker_panic_returns_error_without_deadlock`.

2. **`seg-orch` (Finding #5):**
   - Added `BuildContext::maintenance_budget` and `BuildContext::reserve_build_wave`
     (`crates/rizzdb-txn/src/seg_store/build.rs`) and wired `ConsumerGuard` + `MemoryGuard` on
     `MemoryClass::MaintenanceRecovery` through `fts.rs`, `bitmap_segments.rs`, and
     `json_bitmap.rs` (both parallel clean-run waves and row-scan fallbacks), verifying that
     `verify/cross.rs` already uses the engine `MemoryManager`.
   - Added `derived_and_fts_base_build_memory_bounds_hold_under_tight_budget` in
     `crates/rizzdb-txn/tests/chunked_memory_bound.rs` (`StatsAlloc<System>` over `StdVfs`, both
     `RowStorage::Lsm` and `RowStorage::Column`, 2 MiB budget, verifying heap ceiling and zero
     `MaintenanceRecovery` leak).

3. **`txn-core` (Finding #10):**
   - Added `MemoryGuard::absorb` (`crates/rizzdb-core/src/memory/mod.rs`) and metered
     `staged_unique_existing` in `crates/rizzdb-txn/src/txn/ddl.rs` via `MemoryClass::TxnSpill`
     (`StagedCatalog::staged_unique_guard`, shrunk on savepoint rollback and released on
     commit/abort/error), with `self.check_cancel()?` in both committed and uncommitted scan loops.
   - Routed all `crates/rizzdb-txn/src/txn/spill.rs` readers (`SpillRun`, `KeySpillRun`,
     `MergedWriteIter`, `IdSpillBuffer`, `RowSpillBuffer`, `SpillFile`, `SpillReader`) through the
     shared engine `FilePool` (`get_named` per block/frame + `forget_named` before every
     `vfs.remove`).
   - Added `many_spill_files_share_bounded_file_pool_fd_cap`,
     `staged_unique_index_enforces_txn_spill_budget_and_cancellation`, and
     `concurrent_spilled_txns_and_blobs_share_file_pool_fd_cap`.

4. **Structural delta & verification:**
   - `txn-core`: `direct_vfs_handles` `15 -> 3`, `Det-Struct` `4.9 -> 5.0`.
   - `seg-orch`: `Det-Struct` `6.2 -> 6.3`.
   - Independent read-only review caught missing `BulkFileGuard` `.blb` `FilePool::forget`,
     small-share over-flooring in `reserve_build_wave`/`cur_cap`, and latched `spill_cap` in
     `bitmap_segments`/`json_bitmap`; all fixed and re-verified via `chunked_memory_bound` (4/4)
     and `scripts/check-closeout.py --pre-push` (21/21).

