---
id: ISS-3mvv
title: "Update nightly slow tests for ADR-0090 PK index IDs and evictable cache metadata"
status: done
priority: P0
milestone: MS-0041
depends: []
created: 2026-12-18
closed: 2026-12-18
---

# ISS-3mvv — Update nightly slow tests for ADR-0090 PK index IDs and evictable cache metadata

## Goal

Hosted `nightly.yml` run `50398228947` (followed by a full local `--no-fail-fast` sweep of all 151 workspace slow tests) surfaced two remaining `MS-0041` closeout blockers:

1. **Liveness deadlock in `EngineInner::gc_blobs` (`ADR-0089`):** `gc()` called `gc_blobs()` which unconditionally walked all tables and blocked on `lock_manifest(&self.checkpoint.manifest)` even when zero `.blb` files existed. When `gc()` runs concurrently with (or from a VFS hook inside) `checkpoint()`, which holds the manifest mutex across `Checkpointer::install_edit_with` VFS I/O, `gc()` deadlocked in all three `rizzdb-txn::slow checkpoint::crash_at_every_operation_of_a_checkpoint_wal_interleaving*` tests.
2. **Stale pre-`MS-0041` assertions in nightly-only slow tests:**
   - 15 tests across `crates/rizzdb-bench/src/crash.rs`, `crates/rizzdb-bench/src/bin/memory.rs`, `crates/rizzdb-log/tests/suite/crash.rs`, `crates/rizzdb-txn/tests/fast/lsm_storage.rs`, and `crates/rizzdb-txn/tests/slow/{checkpoint,persisted_crash,process_kill,work_bound}.rs` hardcoded raw secondary `IndexId::ZERO` / `IndexId::new(1)`, `CatalogChange::CreateTable`, or `assert_eq!(n, 1)` from before `ADR-0090` consolidated primary keys onto ordered unique indexes.
   - `crates/rizzdb-lsm/tests/fast/row_groups.rs` (`slow_cold_column_table_fits_the_cache_at_encoded_size`) asserted `BlockCache` resident bytes equaled data-chunk bytes only, omitting the evictable group directory cached by `ISS-eb22`.
3. **`Stall::IndexDelta` error reporting / backoff and `blackbox` `enospc` 20-minute timeout:** `maintain_locked` swallowed `Err(ENOSPC)` from derived index segment flushes (leaving `WriteStalled.cause == None` and tight-spinning flushes without backoff), and `scripts/verify-blackbox.py`'s `enospc` scenario retried 31 inserts after `first_err` (31 × 60 s `WriteStalled` = 31 min > 20 min CI timeout under `ADR-0088` `IndexDelta` share enforcement).

When closed, `gc_blobs` never blocks on an active manifest holder, `Stall::IndexDelta` records failure causes with exponential backoff, and all workspace slow tests and `blackbox` pass cleanly.

## Outcome

- **Deadlock fix (`crates/rizzdb-store/src/blobs.rs`, `crates/rizzdb-store/src/authority.rs`, `crates/rizzdb-txn/src/retention.rs`):** Added `BlobCatalog::has_tracked_blobs()` so `gc_blobs` skips table scans and manifest locking immediately when no `.blb` files exist, and added `try_lock_manifest` so best-effort blob GC skips instead of blocking whenever a checkpoint or compaction currently holds the manifest mutex across VFS I/O.
- **`Stall::IndexDelta` failure reporting & backoff (`crates/rizzdb-txn/src/events.rs`, `maintenance.rs`, `storage.rs`, `scripts/verify-blackbox.py`):** Recorded `TaskName::Index(i)` failure/recovery events with exponential `retry_after` backoff in `ErrorMap` and `maintain_one_result`, propagated errors through `help_inner(Stall::IndexDelta)`, treated only `TaskPanicked` as dead in `storage_task_dead`, respected retry backoff in `wake_stall_target` / `help_retry_at`, and bounded `verify-blackbox.py`'s post-`first_err` retry duration in `enospc` (`>= 5.0 s`).
- **Nightly slow test updates:**
  - `crates/rizzdb-bench/src/crash.rs`: assert `index_readable(i)` and `n == 2` (PK + recovered secondary index) in `index_build_crash_points`.
  - `crates/rizzdb-bench/src/bin/memory.rs`: capture the returned `IndexId` from `create_index` across all three subcommands instead of using hardcoded `INDEX`.
  - `crates/rizzdb-log/tests/suite/crash.rs`: match both `CatalogChange::CreateTable` and `CatalogChange::CreateTableWithIndexes`.
  - `crates/rizzdb-lsm/tests/fast/row_groups.rs`: account for the evictable group directory's `BlockCache` charge alongside data chunks.
  - `crates/rizzdb-txn/tests/fast/lsm_storage.rs` and `crates/rizzdb-txn/tests/slow/{checkpoint,persisted_crash,process_kill,work_bound}.rs`: capture returned `IndexId`s (or look up by name / shift constants past PK indexes) instead of hardcoding `IndexId::ZERO`/`IndexId::new(1)`.
- **Verification:** Verified all 20 previously failing/stalled slow tests + `out_of_row_blobs` + `background_errors` + `storage_policy` + `fts_segments_enospc_crash_and_recovery_with_16m_headroom` in `release-checked`, `scripts/check-scripts.py`, `scripts/check-closeout.py --pre-push`, and hosted `nightly.yml`.

