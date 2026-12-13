---
id: ISS-waht
title: "Fix Round 15 txn/index P0s: return CommitOutcomeUnknown on ambiguous bulk_load manifest sync, bound JsonBitmapIndex RAM & streaming persistence, and cap FTS/JBM build/persist buffers"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-waht — Fix Round 15 txn/index P0s: return CommitOutcomeUnknown on ambiguous bulk_load manifest sync, bound JsonBitmapIndex RAM & streaming persistence, and cap FTS/JBM build/persist buffers

## Goal

Fix both confirmed P0 findings from Red-Team Round 15 Domain 2 (Transactions, Concurrency & Indexes):

1. **Return `Error::CommitOutcomeUnknown` on ambiguous `bulk_load` manifest sync (`crates/rizzdb-txn/src/bulk_load.rs`):**
   - When `manifest.install_edit(...)` fails with `manifest.deletions_suspended() == true` (for example `sync_data` returns `EIO` after manifest frame bytes persisted), `bulk_load_try_with_mode_bounded` must keep `guard.installed = true`, poison the engine, and return `Err(Error::CommitOutcomeUnknown)` instead of raw `Err(Error::Io)` (`ADR-0003`).
2. **Enforce hard memory bounds on `JsonBitmapIndex`, streaming `.jbm` persistence, FTS/JBM concurrent build/persist buffers, `FtsBulkBuilder`, and `checkpoint_volume_due()`:**
   - In `crates/rizzdb-index/src/json_bitmap.rs`: cap indexed text scalar length at `MAX_JSON_BITMAP_TEXT_LEN` (1 KiB, spilling longer values to `overflow_docs`), enforce configurable `max_bytes` with automatic largest-path overflow spilling (zero false negatives under `ADR-0008`), and add streaming `JsonBitmapIndex::write_with_ts` (CRC32C-checked `RZJBM\0\0\x01`) so `JsonBitmapStore::persist_one` streams directly to disk without allocating a contiguous `Vec<u8>`.
   - In `crates/rizzdb-txn/src/{fts,json_bitmap,open,storage}.rs` and `crates/rizzdb-index/src/fts/bulk.rs`: configure `FtsStore` and `JsonBitmapStore` budgets from `LsmConfig::memory_budget`, cap `build_buffer` and `persist_buffer` (degrading cleanly to `scan_fallback` or skipping stale swap on overflow), check `FtsBulkBuilder::estimated_bytes()` against the build budget, and include dirty FTS delta pressure in `checkpoint_volume_due()`.

## Outcome

- Updated `crates/rizzdb-txn/src/bulk_load.rs` so `bulk_load_try_with_mode_bounded` returns `Err(Error::CommitOutcomeUnknown)` whenever `manifest.install_edit` fails with `manifest.deletions_suspended() == true` (while retaining `guard.installed = true` and engine poisoning per `ADR-0003` and `ADR-0051`).
- Hardened `JsonBitmapIndex` (`crates/rizzdb-index/src/json_bitmap.rs`):
  - Added `MAX_JSON_BITMAP_TEXT_LEN = 1_024` (spilling longer text scalars into `overflow_docs` with zero false negatives under `ADR-0008`).
  - Added configurable `max_bytes` (`DEFAULT_MAX_JSON_BITMAP_BYTES = 32 MiB`, `with_max_bytes`/`set_max_bytes`) with automatic largest-path overflow spilling so RAM and `.jbm` sidecar size stay strictly within budget.
  - Added streaming `JsonBitmapIndex::write_with_ts` (64 KiB scratch buffer + incremental `crc32c_append`) and updated `JsonBitmapStore::persist_one` to stream directly to disk without allocating a contiguous `Vec<u8>`.
- Hardened `FtsStore`, `JsonBitmapStore`, `FtsBulkBuilder`, and `checkpoint_volume_due()` (`crates/rizzdb-index/src/fts/bulk.rs`, `crates/rizzdb-txn/src/{fts,json_bitmap,open,storage}.rs`):
  - Configured both stores from `LsmConfig::memory_budget`, capped concurrent `build_buffer` and `persist_buffer` bytes (degrading cleanly to `scan_fallback` or preserving dirty live state on overflow), added O(1) `FtsBulkBuilder::estimated_bytes()` checked during sharded/scan/in-memory FTS builds (with non-failing `scan_fallback` on `Engine::open()`), and unified `checkpoint_volume_due()` with dirty FTS delta pressure.
- Added permanent unit and Lsm+Column integration regression tests (`text_length_cap_budget_spill_and_streaming_roundtrip`, updated `bulk_load_manifest_sync_survived_poisons_and_prevents_lost_commit`, and `jbm_and_fts_memory_budget_bounds_and_streaming_persist`).
- Verified via `scripts/check-closeout.py --pre-push` (1575/1575 tests, clippy, fmt, xtask, records) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.
- Friction / suggestions: none.


