---
id: ISS-9t70
title: "Fix Round 13 storage/txn P0s: run timestamp bounds & merge dedup corruption check, post-close DDL/sidecar gate, transactional DDL commit atomicity & streaming index check"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-9t70 — Fix Round 13 storage/txn P0s: run timestamp bounds & merge dedup corruption check, post-close DDL/sidecar gate, transactional DDL commit atomicity & streaming index check

## Goal

Fix all 4 P0 findings (plus Domain 1 P1/P2 hygiene) discovered in Red-Team Round 13 across Storage & Durability and Transactions, Concurrency & Indexes:

1. **`.run` entry timestamp bounds & `MergeCursor` duplicate `(key, ts)` rejection (`crates/rizzdb-lsm/`):**
   - Validate every `IndexEntry.last_ts` and column `GroupMeta.{min_ts, max_ts}` against `[props.min_ts, props.max_ts]` in `RunHandle::open_format`.
   - Validate every decoded entry timestamp against `[props.min_ts, props.max_ts]` in `decode_block`, `decode_row_block_into`, and `check_keys` (column group `ChunkId::Timestamps` already validates against `GroupMeta.{min_ts, max_ts}`).
   - Make `MergeCursor::from_sources` / `find_min` return `Err(Error::StorageCorrupted)` on duplicate `(key, ts)` across overlapping sources instead of a debug-only `debug_assert_ne!` that previously caused a release-build `assert_eq!` panic in `RunWriter::push_any`, with a defense-in-depth `last_written_ts` check in `Compaction::step_inner`.
   - Also harden `colscan::group::check_skipped` to return `Err(StorageCorrupted)` instead of `assert!`, and use `checked_add` for `JsonShredded` chunk/residual slicing in `encoding/mod.rs`.
2. **Post-close WAL append & sidecar mutation gate (`crates/rizzdb-txn/`):**
   - Introduce `EngineInner::ddl_section()` checking `poisoned` and `self.close.check()?` inside the commit section (and check `self.close.check()?` in `ddl_append()` as defense-in-depth), switching all auto-commit/lifecycle DDL sites (`ddl.rs`, `fts.rs`, `json_bitmap.rs`, `build.rs` `Phase::Flag`, `txn/ddl.rs`) to use it and handling `Err(Error::Closed)` cleanly in `build_step` and `reap_dropped_tables`.
   - Guard `.fts`/`.jbm` sidecar builds, writes, and file removals with `CloseState::gate` so sidecars cannot mutate concurrently with or after `shut_down()`.
   - Keep committed FTS/JsonBitmap indexes live (falling back to in-memory or scan-fallback rather than calling `remove_index`) if transient VFS I/O fails after WAL commit.
3. **Transactional DDL `commit_with_ddl` commit atomicity (`crates/rizzdb-txn/src/txn/ddl.rs`):**
   - Register existing tables receiving a staged non-unique variable-key (`TEXT`) ordered index in `staged.unique_index_tables` so FCW 2 rejects concurrent mutations with `WriteConflict` before WAL commit.
   - Never return `Err(...)` from `commit_with_ddl` (or detach committed FTS/JBM indexes) after `commit_pair` has already durably committed and published `final_ts`.
4. **Streaming bounded-memory index pre-validation in `Txn::create_index_def` (`crates/rizzdb-txn/src/txn/ddl.rs`):**
   - Replace `self.scan(table)?` full-table materialization with projected chunked streaming (`Projection::Columns`), using $O(1)$ memory for non-unique variable-key checks and metering unique key validation against `min(lsm.write_buffer_bytes(), 64 MiB)` with `Error::MemoryBudgetExceeded`.

## Outcome

All 4 Round 13 storage/transaction/index P0s (plus Domain 1 P1/P2 hygiene) are fixed with permanent regression tests:

- **`.run` timestamp bounds & merge dedup (`crates/rizzdb-lsm/`):**
  - `RunHandle::open_format` validates every `IndexEntry.last_ts` and column `GroupMeta.{min_ts, max_ts}` against `[props.min_ts, props.max_ts]`.
  - `decode_block`, `decode_row_block_into`, and `check_keys` validate every decoded entry timestamp against `[props.min_ts, props.max_ts]`.
  - `MergeCursor::from_sources` / `find_min` returns `Err(Error::StorageCorrupted)` on duplicate `(key, ts)` across overlapping sources instead of debug-asserting into a release-build `RunWriter::push_any` panic, backed by a defense-in-depth `last_written_ts` ordering check in `Compaction::step_inner`.
  - Hardened `colscan::group::check_skipped` to return `Err(StorageCorrupted)` instead of `assert!`, and switched `JsonShredded` subcolumn/residual slicing in `encoding/mod.rs` to `checked_add`.
- **Post-close DDL & sidecar gate (`crates/rizzdb-txn/`):**
  - Added `EngineInner::ddl_section()` checking `poisoned` and `self.close.check()?` inside the commit section (plus `self.close.check()?` in `ddl_append()`), switched all auto-commit/lifecycle DDL sites (`ddl.rs`, `fts.rs`, `json_bitmap.rs`, `build.rs` `Phase::Flag`, `txn/ddl.rs`), handled `Error::Closed` cleanly in `build_step` and `reap_dropped_tables`, and guarded `.fts`/`.jbm` builds and sidecar file removals with `CloseState::gate`.
  - Added in-memory and `scan_fallback` degradation in `finish_staged_fts_build` / `finish_staged_jbm_build` so transient VFS errors after WAL commit keep committed FTS/JSON-bitmap indexes live instead of detaching them via `remove_index`.
- **Transactional DDL atomicity & streaming validation (`crates/rizzdb-txn/src/txn/ddl.rs`):**
  - Registered existing tables receiving staged non-unique variable-key (`TEXT`) ordered indexes in `staged.unique_index_tables` (FCW 2), and stopped returning `Err` or detaching committed FTS/JBM indexes in `commit_with_ddl` after `commit_pair` has durably committed and published `final_ts`.
  - Replaced `self.scan(table)?` in `Txn::create_index_def` with projected chunked streaming (`Projection::Columns`), using $O(1)$ memory for non-unique variable-key validation and enforcing `Error::MemoryBudgetExceeded` against `min(lsm.write_buffer_bytes(), 64 MiB)` for unique key tracking.
- **Verification:** `scripts/check-closeout.py --pre-push` (1563/1563 tests, including 4 new regression tests across `run_format.rs`, `engine_close.rs`, and `transactional_ddl.rs`) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` passed cleanly.


