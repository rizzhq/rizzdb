---
id: ISS-2bcz
title: "Fix Round 14 txn/index P0s: FTS/JBM post-commit atomicity, transactional unique index fence across reopen, background FTS/JBM persistence & delta-rebasing persist_one"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-2bcz — Fix Round 14 txn/index P0s: FTS/JBM post-commit atomicity, transactional unique index fence across reopen, background FTS/JBM persistence & delta-rebasing persist_one

## Goal

Fix all 3 confirmed P0 findings (plus 2 P1s) from Red-Team Round 14 Domain 2 (Transactions, Concurrency & Indexes):

1. **Auto-commit FTS & JSON-bitmap post-commit atomicity (`crates/rizzdb-txn/src/{fts,json_bitmap}.rs`):**
   - Never return definite `Err` from `create_fulltext_index_inner` / `create_json_bitmap_index_inner` after `ddl_append` + `publish_ddl` has already durably committed the index in WAL and catalog (degrade cleanly to in-memory or `scan_fallback`, matching `commit_with_ddl`).
2. **Preserve unique-index write fence across crash/reopen (`crates/rizzdb-txn/src/open.rs`):**
   - Restore `staged_unique_building` on `Engine::open()` for all building unique ordered indexes (not only those referenced by a foreign key), preventing concurrent duplicate commits after crash/reopen from destroying a committed transactional `CREATE UNIQUE INDEX`.
3. **Bounded FTS/JSON-bitmap delta memory under `Maintenance::Background` and continuous writes (`crates/rizzdb-txn/src/{storage,fts}.rs`):**
   - Persist dirty FTS/JSON-bitmap sidecars and reconcile memory budget in `checkpoint_step_inner`, and trigger `checkpoint_due()` when dirty FTS delta bytes exceed `write_buffer_bytes() / 4`.
   - Add a `persist_buffer` delta-rebase path in `FtsStore::persist_one` so concurrent commits landing during `.fts` streaming + fsync are replayed onto the newly persisted lazy disk-backed segment instead of discarding `disk_fts` and leaving deltas pinned in RAM.
4. **Domain 2 P1 fixes:**
   - Avoid double-stripping `"$."` in `Txn::json_bitmap_facet_counts` (`crates/rizzdb-txn/src/json_bitmap.rs`).
   - Merge disk `base` and in-memory `delta` prefix matches before truncating to `max` in `FtsIndex::resolve_prefix_postings` (`crates/rizzdb-index/src/fts/mod.rs`).

## Outcome

Fixed all 3 Round 14 Domain 2 P0s and 2 P1s structurally:

- **Auto-commit FTS & JSON-bitmap post-commit atomicity:** `create_fulltext_index_inner` (`crates/rizzdb-txn/src/fts.rs`) and `create_json_bitmap_index_inner` (`crates/rizzdb-txn/src/json_bitmap.rs`) now return `Ok((def.id, commit_ts))` once `ddl_append` + `publish_ddl` durably commits the index in WAL and catalog, degrading cleanly to in-memory or `scan_fallback` on transient post-commit backfill faults instead of returning a definite `Err` for a committed index.
- **Unique-index write fence across crash/reopen:** `Engine::open` (`crates/rizzdb-txn/src/open.rs`) now restores `staged_unique_building` for every building unique ordered index (not only FK-referenced ones), preventing concurrent duplicate commits after crash/reopen from destroying a committed unique index during `Phase::Validate`.
- **Bounded FTS/JSON-bitmap delta memory under background maintenance and continuous writes:** `checkpoint_due()` triggers when dirty FTS memory exceeds `write_buffer_bytes() / 4`, `checkpoint_step_inner()` persists dirty FTS/JSON-bitmap sidecars and reconciles the memory budget (`crates/rizzdb-txn/src/storage.rs`), and `FtsStore::persist_one` (`crates/rizzdb-txn/src/fts.rs`) arms an RAII-guarded `persist_buffer` during disk streaming/fsync so concurrent commits are replayed onto the lazy disk-backed segment instead of discarding the compaction.
- **P1 fixes:** Eliminated double `"$."` stripping in `Txn::json_bitmap_facet_counts` (`crates/rizzdb-txn/src/json_bitmap.rs`) and merged disk `base` and in-memory `delta` prefix matches in sorted term order before applying the 64-term cap in `FtsIndex::resolve_prefix_postings` (`crates/rizzdb-index/src/fts/mod.rs`).
- **Verification:** Added permanent regression tests in `crates/rizzdb-index/src/fts/tests.rs`, `crates/rizzdb-txn/tests/fast/storage_policy.rs`, and `crates/rizzdb-txn/tests/fast/transactional_ddl.rs` across `RowStorage::Lsm` and `RowStorage::Column`; `scripts/check-closeout.py --pre-push` (1568/1568 passed) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` passed cleanly.
- **Friction / suggestions:** none.


