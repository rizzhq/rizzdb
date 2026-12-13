---
id: ISS-6xww
title: "Fix Round 12 storage/txn P0s: backfill durability & bounded spill merge, maintain gate deadlock, shared RowCache budget, max key size"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
adrs: [ADR-0014, ADR-0025]
closed: 2026-12-13
---

# ISS-6xww — Fix Round 12 storage/txn P0s: backfill durability & bounded spill merge, maintain gate deadlock, shared RowCache budget, max key size

## Goal

Fix all five confirmed Round 12 Storage/Durability and Txn/Indexes P0 defects plus three adjacent hygiene issues:

1. **Online ordered-index backfill durability (`Durability::Async` crash safety):** `BuildJob` in `crates/rizzdb-txn/src/build.rs` scans at `scan_ts = pin.ts()` (which can include unsynced `Async` commits above `durable_ts`) and installs `IndexTreeState::Backfilled` into `MANIFEST` without calling `self.lsm_env.make_durable(scan_ts)`. After a crash, phantom entries remain in the index tree, causing `missing_index_row` or broken uniqueness. Carry `scan_ts` through `Phase::Merge` / `Phase::Install` and call `make_durable(scan_ts)` before `install_backfill`.
2. **Bounded-fan-in backfill spill merge and shared `RunFiles` FD cap:** `LsmAuthority::backfill_merge` (`crates/rizzdb-txn/src/lsm/index_trees.rs`) opens temporary spill runs without `.with_files(self.env.files.clone())`, and `BuildJob` accumulates unbounded spills and merges them all at once, risking `EMFILE` livelock and unbounded merge memory. Attach `self.env.files` and compact spills in bounded-fan-in multi-pass merges (tiered during `Phase::Scan` plus incremental `Phase::Merge`), retiring consumed temporary files immediately.
3. **`EngineInner::maintain()` holding `CloseState::gate` across `build_step()`:** `crates/rizzdb-txn/src/maintenance.rs` holds `_gate` across `build_step()`, keeping thread-local `GATE_DEPTH >= 1` when `build_step` drops its inner guard and calls `drop_index_with_failure` -> `end_dropped_build` -> `assert_not_held(); task.stop()` (debug panic, release 3-way deadlock with `Engine::close()`). Every sub-step in `maintain()` manages its own close gate, so `maintain()` must not wrap them in an outer gate.
4. **Shared, budget-reconciled `RowCache`:** `LsmAuthority` allocates an independent `RowCache` (`32 MiB` default) per table completely outside `LsmConfig::memory_budget` and `reconcile_memory_budget()`. Move `RowCache` into `LsmEnv` as one engine-wide shared cache carved out of `LsmConfig::cache_bytes()` (`effective_row_cache_bytes` + `block_cache_bytes`), add per-table `TableRowCache` views preserving the loom-verified Dekker handshake and `Drop` cleanup, and shrink both caches dynamically in `reconcile_memory_budget()`.
5. **Bounded encoded PK and ordered-index key size (`MAX_ENCODED_KEY_BYTES`):** Unbounded `TEXT` primary keys or ordered-index keys can exceed `MAX_MANIFEST_LEN` (64 MiB) in `RunRef::{min_key, max_key}`, permanently bricking flushing, checkpointing, and recovery. Enforce `MAX_ENCODED_KEY_BYTES = 16 * 1024` on all write paths (`TableDef::check_row`, `Txn::insert*`, `Txn::update*`, transactional `create_index`, online `BuildJob` backfill, and `Txn::commit` defense-in-depth) while keeping lookup probes permissive.
6. **Adjacent hygiene:** Account for attached ordered-index trees in `recovery.rs`'s replay spill file-ID lease check, and use overflow-free `u128` rational comparison in `rizzdb-lsm/src/compact.rs`.

When this issue closes, all five P0s have permanent regression tests (including loom verification for `RowCache` coherency), `ADR-0014` and `ADR-0025` are amended, and all closeout checks and CI workflows pass.

## Outcome

Fixed all five confirmed Round 12 Storage/Durability and Txn/Indexes P0 defects plus adjacent hygiene issues:

1. **Online ordered-index backfill durability (`Durability::Async` crash safety):** `Phase::Merge` and `Phase::Install` in `crates/rizzdb-txn/src/build.rs` now carry `scan_ts` from the scan pin and call `self.lsm_env.make_durable(scan_ts)?` before `lsm.install_backfill(...)` persists `IndexTreeState::Backfilled` into `MANIFEST` (`ADR-0023`).
2. **Bounded-fan-in backfill spill merge and shared `RunFiles` FD cap:** `LsmAuthority::backfill_merge` (`crates/rizzdb-txn/src/lsm/index_trees.rs`) now attaches `.with_files(self.env.files.clone())`, and `BuildJob` compacts temporary spills via tiered compaction during `Phase::Scan` plus incremental bounded-fan-in `Phase::Merge` (`fanin = max_open_runs.clamp(2, 16)`), retiring consumed temporary runs immediately.
3. **`EngineInner::maintain()` close gate deadlock fix:** `crates/rizzdb-txn/src/maintenance.rs` now drops `_gate` before stepping `self.build_step(i)`, preserving single-gate acquisition for `rep`/`storage`/`checkpoint` steps while guaranteeing `drop_index_with_failure` -> `end_dropped_build` -> `TaskHandle::stop()` runs strictly outside `CloseState::gate`.
4. **Engine-wide shared, budget-reconciled `RowCache` (`ADR-0014` amendment):** Moved `RowCache` into `LsmEnv` carved out of `memory_budget / 2` (`effective_row_cache_bytes = row_cache_bytes.min(cache_bytes() / 2)`, `block_cache_bytes = cache_bytes() - effective_row_cache_bytes`), added per-table `TableRowCache` views preserving exact per-table Dekker `has_entries_for_writer` coherency and `LsmAuthority::drop` cleanup, and reconciled both `RowCache` and `BlockCache` dynamically inside `EngineInner::reconcile_memory_budget()`. Also fixed three `std::sync::Arc` vs `rizzdb_base::sync::Arc` annotations in `crates/rizzdb-txn/src/txn/ddl.rs` so `--cfg loom` builds and verifies both `loom_row_cache_*` proofs cleanly.
5. **Bounded stored key size (`MAX_ENCODED_KEY_BYTES = 16 * 1024`, `ADR-0025` amendment):** Added `MAX_ENCODED_KEY_BYTES` and `check_encoded_key_len` in `crates/rizzdb-core/src/key.rs` and enforced it across `TableDef::check_row`, `Txn::insert*`, `Txn::update*`, transactional `create_index_def`, online `BuildJob` backfill (non-retryable `Error::InvalidValue`), and `Txn::commit`, while keeping read/lookup probes unrestricted.
6. **Adjacent hygiene:** Accounted for attached ordered-index trees (`2 + lsm.index_tree_count()`) in `crates/rizzdb-txn/src/recovery.rs`'s replay spill file-ID lease check, and replaced unchecked `u128` cross-multiplication in `crates/rizzdb-lsm/src/compact.rs` with overflow-free 256-bit `mul_u128_wide` / `ratio_gt`.

Verification: 5 new permanent regression tests in `crates/rizzdb-txn/tests/fast/index_build.rs` (across both `Lsm` and `Column` storage), `loom_row_cache_*` exhaustive release loom proofs (2/2 passed), `scripts/check-closeout.py --pre-push` (1557/1557 passed), `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, and `scripts/records.py check` all green.


