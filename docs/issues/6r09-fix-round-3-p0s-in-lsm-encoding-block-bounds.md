---
id: ISS-6r09
title: "Fix Round 3 P0s in LSM encoding/block bounds, recovery u64::MAX, truncate race, FTS/JBM u32 boundary, and DDL skip_index deltas"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-6r09 — Fix Round 3 P0s in LSM encoding/block bounds, recovery u64::MAX, truncate race, FTS/JBM u32 boundary, and DDL skip_index deltas

## Goal

Fix all confirmed Round 3 Storage, Recovery, Durability, and Txn/DDL P0 and P1 findings:
1. `plain_ends` (`rizzdb-lsm/src/encoding/fused.rs`) uses unchecked addition on corrupted `ForHdr` `u64` offsets, panicking in debug mode and constructing inverted `Range<usize>` slices that panic in release mode.
2. `Block::decode_v4_owned` and `Block::decode_v3_mode` (`rizzdb-lsm/src/run/block.rs`) allow unbounded prefix expansion up to 4–8 GiB OOM from a ~300 KB LZ4 block.
3. Manifest, system-file, and WAL decoding/validation do not reject `Timestamp::MAX`, `txn_id == u64::MAX`, or `row_id.sequence == u64::MAX`, causing unconditional release-mode `"timestamp overflow"` panics or `u64` wrap-around during recovery.
4. `Engine::truncate_table` (`rizzdb-txn/src/ddl.rs`) accesses `ro.catalog.table(table)` without checking `ro.pin.check_live()`, panicking with `"table has no storage"` under concurrent `drop_table` + `gc` + `reap_dropped_tables`.
5. `clean_group_doc_ids` (`rizzdb-txn/src/lsm/read.rs`) overflows `u32` (`start..start + g.puts`) when a dense clean format-2 group ends at `u32::MAX` (silently dropping the group in release builds), and `load_or_build_fts`/`load_or_build_json_bitmaps` hardcode `has_u64_row_ids = false` on sidecar reopen (silently omitting rows with `sequence > u32::MAX`).
6. `Txn::prepare_dml_for_ddl_commit` (`rizzdb-txn/src/txn/ddl.rs`) omits the `skip_index` `WriteOp::Patch` guard (and `drop_column_inner` rewrites `Patch` to `Update` without recording ordered-index pre-images), emitting spurious `IndexDelta`s on mixed DDL+DML commits that panic and permanently poison the engine.
7. P1/P2 hardening: use `usize` arena offsets in `LsmAuthority::key_chunk` / `RowCache::get_batch`, include `CreateTableWithIndexes` in `StagedCatalog::is_staged_unique_index`, and check `index_dropped` in bitmap `index_query` / `facet_plan`.

## Outcome

- `crates/rizzdb-lsm/src/encoding/fused.rs`: Replaced unchecked addition in `plain_ends` with `checked_add` so corrupted `ForHdr` `u64` offsets return `Err` instead of panicking or forming inverted `Range<usize>` slices.
- `crates/rizzdb-lsm/src/run/block.rs`: Enforced `crate::lz4::MAX_DECOMPRESSED_BYTES` on expanded `raw` length in both `Block::decode_v4_owned` and `Block::decode_v3_mode`, eliminating prefix-expansion OOM bombs.
- `crates/rizzdb-log/src/{manifest/entries.rs, components.rs, meta.rs, wal.rs, recovery.rs}` and `crates/rizzdb-txn/src/lsm/apply.rs`: Rejected `Timestamp::MAX`, `txn_id == u64::MAX`, and `row_id.sequence == u64::MAX` in manifest, system-file, WAL reader, meta validation, and recovery finalization, and hardened `next_sequence` updates with `saturating_add(1)`.
- `crates/rizzdb-txn/src/ddl.rs`: Added `ro.pin.check_live()?` and `ro.catalog.tables.get(&table).ok_or(Error::SnapshotTooOld)?` in `Engine::truncate_table`.
- `crates/rizzdb-txn/src/{lsm/read.rs, lsm/row_cache.rs, fts.rs, json_bitmap.rs}`: Fixed `clean_group_doc_ids` to use inclusive `start..=(g.last_seq as u32)`, derived `has_u64_row_ids` from durable `next_sequence > u32::MAX + 1` on FTS and JSON-bitmap sidecar reload, and widened `RowCache::get_batch` arena offsets to `usize`.
- `crates/rizzdb-txn/src/{txn/ddl.rs, index/read.rs}`: Added the `skip_index` `WriteOp::Patch` guard to `prepare_dml_for_ddl_commit`, recorded ordered-index pre-images when `drop_column_inner` converts a `skip_index` `Patch` into `Update`, included `CreateTableWithIndexes` in `StagedCatalog::is_staged_unique_index`, and checked `index_dropped` in `index_capture` (returning `Error::NotCovered` per `ADR-0030` decision 7).
- Verified with targeted regression tests across `rizzdb-lsm`, `rizzdb-log`, and `rizzdb-txn`, `scripts/check-closeout.py --pre-push`, and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.
