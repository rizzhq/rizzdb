---
id: ISS-2nhb
title: "Fix Round 6 Storage and Txn P0s: row-run type checks, manifest replay_from, staged unique FK fence"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-2nhb — Fix Round 6 Storage and Txn P0s: row-run type checks, manifest replay_from, staged unique FK fence

## Goal

Fix all confirmed Round 6 Storage and Txn P0 findings (plus adjacent P1 hardening):
1. Crafted row-format `.run` slot type mismatches causing release-build panics or silent logical-type reinterpretation (`crates/rizzdb-core/src/batch.rs`, `crates/rizzdb-log/src/codec.rs`, `crates/rizzdb-lsm/src/colscan/{mod,entries}.rs`, `crates/rizzdb-lsm/src/run/{block,fetch}.rs`): validate both physical and logical `DataType::admits` compatibility when pushing walked/decoded row values into columnar `Column`s and return `Error::StorageCorrupted` cleanly.
2. Crafted manifest `table.replay_from == u64::MAX` causing `timestamp overflow` panic in `EngineReplay::open` (`crates/rizzdb-log/src/manifest/entries.rs`, `crates/rizzdb-txn/src/recovery.rs`): reject `replay_from == Timestamp::new(u64::MAX)` in `ManifestV2::validate` and use `checked_next()` in `EngineReplay::open`.
3. Transactional `CREATE UNIQUE INDEX` + `CREATE TABLE ... REFERENCES` orphaning a Foreign Key on crash recovery or when `workers == 0` (`crates/rizzdb-txn/src/{txn/ddl.rs, open.rs, build.rs, ddl.rs}`): track `staged_unique_building` per `IndexId` across `CommitSection`, populate it unconditionally on commit and on `Engine::open` for every non-ready unique index before opening to writers, release it only when that index becomes `IndexReady` or is dropped/failed, and never drop/fail an FK-referenced unique index while leaving an orphaned FK.
4. P1 hardening: register `compact_spill_runs` output `FileId`s in `spill_files` before returning on error, check dropped index before `debug_assert!(ready(&m))` in `install_backfill`, and cap per-table active ordered indexes at `u16::MAX` in DDL validation.

## Outcome

Fixed all confirmed Round 6 Storage and Txn P0 findings and adjacent P1 hardening across `rizzdb-core`, `rizzdb-log`, `rizzdb-lsm`, and `rizzdb-txn`:
- **Row-format `.run` slot type validation:** Added `Column::try_push` enforcing `DataType::admits` in release builds, updated `rizzdb-log::codec::push_walked_value` to check exact `expected_type` on fast tags (`Bool`/`Int64`/`Float64`/`Text`) and delegate all other tags through `try_push`, and updated `colscan::emit_winner` to propagate mismatches as `Error::StorageCorrupted`.
- **Manifest `replay_from == u64::MAX` protection:** Rejected `table.replay_from == u64::MAX` in `ManifestV2::validate` (`check_component`) and replaced `replay_from.next()` with `replay_from.checked_next()` returning `Error::StorageCorrupted` in `EngineReplay::open`.
- **Lifecycle-owned unique-index FK build fence:** Replaced the transient `StagedUniqueBuildGuard` counter with `CommitSection::staged_unique_building: HashMap<TableId, HashSet<IndexId>>` populated unconditionally on transactional commit (including when `workers == 0`) and restored in `Engine::open` for any live non-ready unique index with an FK dependent; cleared only on `IndexReady`, `DropIndex`, `IndexFailed`, `DropTable`, or `TruncateTable`. Removed the `auto_failure.is_none()` bypass in `drop_index_with_failure` and poisoned instead of committing `IndexFailed` for FK-backed unique indexes.
- **P1 hardening:** Registered `compact_spill_runs` output `FileId`s before error propagation so intermediate spill runs are retired on `DuplicateKey`/cancellation, reordered the dropped-index check ahead of `debug_assert!(ready(&m))` in `install_backfill`, and capped active ordered indexes per table at `u16::MAX` in both standalone and transactional DDL.
- **Verification:** Added permanent regression tests (`append_walked_row_slots_rejects_physical_and_logical_type_mismatches`, manifest `u64::MAX` validation, `staged_unique_index_with_fk_fences_writers_under_zero_workers_and_across_reopen` across LSM and Column storage). Passed `scripts/check-closeout.py --pre-push` (1537/1537 tests, `fmt`, `clippy`, `xtask`, `records.py`) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.


