---
id: ISS-kbja
title: "JSON path index as segments"
status: done
priority: P1
milestone: MS-0040
depends: [ISS-kjhz]
created: 2026-12-15
closed: 2026-12-18
---

# ISS-kbja — JSON path index as segments

## Goal

Move the JSON path bitmap index to the segment lifecycle and format of the bitmap index; the 256-path and 32 MiB resident caps go away.

## Behavior

- `crates/rizzdb-index/src/segment/json_bitmap.rs` implements the `IndexSegmentFamily::JsonBitmap` `.seg` format (`RZSEG\0\0\x01`, 32 KiB CRC-32C blocks read through the shared `SegmentCache`/`BlockCache`), keyed by `JsonKey { path, sub: Overflow | Scalar(Value) }` with per-block `type_mask` metadata, signed 64-bit `PBitmap` deltas (`JsonBitmapDelta`), streaming k-way merge (`plan_merge`: max 1 base + 4 deltas, 2% base-merge threshold), `OnceLock<RetireQueue>` close-before-retire (`ADR-0036`), and wait-free 64-bit `JsonBitmapSnapshot` evaluation (`Values`, `Range`, cross-type coercion, signed `i64` additive facet counts, MVCC dirty recheck).
- Removed the 256-path cap, 65,536-values-per-path cap, 32 MiB resident cap, `u32` doc-ID truncation / `has_u64_row_ids` fallback, `scan_fallback`, and `jbm-*.jbm` sidecar persistence. Single-key length guards (`MAX_JSON_BITMAP_PATH_LEN = 256`, `MAX_JSON_BITMAP_TEXT_LEN = 1_024`) continue spilling to `overflow_any`/`Overflow` for exact recheck.
- `crates/rizzdb-txn/src/json_bitmap.rs` replaces the sidecar `JsonBitmapStore` with the manifest-registered segment lifecycle: prepared pre-images (`prepare_for_writes` + chunked/spilled commits), bounded delta freeze/flush via `TaskName::Index(id)` maintenance, ascending `io_lock` checkpoint capture & `flush_all_for_close`, chained `defer_retire_owned` across segment stores, LSM GC `cap_gc_horizon` + `RaiseReplayFrom`, WAL-tail-only crash recovery in `recovery.rs` (P3 rebuild only on corrupt/missing `.seg`), and spilled own-write overlay support.

## Tests

- Unit test: `rizzdb-index::segment::json_bitmap::tests::json_segment_unlimited_paths_64bit_rows_flush_merge_and_eval` (>320 paths, 64-bit RowIds > `u32::MAX`, signed updates/deletes/no-ops, float-to-int coercion, signed facet counts, base merge).
- Integration tests (`crates/rizzdb-txn/tests/fast/json_bitmap_segments.rs`):
  - `json_segments_exceed_old_256_path_cap_and_stay_memory_bounded` (>320 distinct paths, delta merge `<= 4`, base merge `>2%`, bounded `representation_bytes().json_bitmap`, cross-type `Float64`/`Int64` range coercion, `IndexVsScanOracle`).
  - `json_segments_native_64bit_row_ids_across_flush_merge_and_reopen` (native 64-bit `RowId`s `> u32::MAX`, MVCC historical dirty recheck, clean reopen with zero rebuild).
  - `json_segments_crash_wal_tail_recovery_backup_and_drop_across_storages` (`Reference`/`Lsm`/`Column` unclean crash WAL-tail recovery with zero rebuild, online backup/restore, `DROP INDEX` checkpoint retirement).
  - `json_segments_cover_cross_table_commits_and_overflow_any_mvcc` (cross-table commit coverage without `NotCovered`, `overflow_any` transition MVCC dirty recheck).
- Updated `rizzdb-query::fast sql::json_facets::json_bitmap_index_persistence_corruption_recovery_mvcc_and_drop` (P3 `.seg` corruption rebuild & `DROP INDEX` retirement) and `rizzdb-txn::fast storage_policy::memory_budget_accounts_key_log_drop_table_conflicts_indexes_and_trims_block_cache`.

## Outcome

- Independent fresh-agent adversarial review completed; all 9 concrete concurrency/durability/MVCC/memory-accounting findings fixed and regression-tested.
- Verification passed:
  - `./scripts/check-closeout.py --pre-push`: 13/13 passed (1,589/1,589 CI tests, 8/8 bench bins, Shuttle, Loom, Experimental, Rustdoc, Clippy all-targets + lib/bins, `xtask check-disallowed`, `records check`, `fmt`).
  - `./scripts/check-closeout.py --differentials`: 313/313 passed.
  - `CRASH_CAMPAIGN_SEEDS=2 ./scripts/crash-campaign.py`: 12/12 passed.
  - `cargo nextest run -p rizzdb-txn --test slow persisted_crash`: 3/3 passed.
