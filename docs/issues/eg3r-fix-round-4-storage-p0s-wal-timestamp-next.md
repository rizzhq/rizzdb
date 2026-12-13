---
id: ISS-eg3r
title: "Fix Round 4 Storage P0s: WAL Timestamp::next, Checkpointer u64::MAX, LsmColumnScan u64::MAX, BlockCache u16 part, JsonShredded floats"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-13
closed: 2026-12-13
---

# ISS-eg3r — Fix Round 4 Storage P0s: WAL Timestamp::next, Checkpointer u64::MAX, LsmColumnScan u64::MAX, BlockCache u16 part, JsonShredded floats

## Goal

Fix all confirmed Round 4 Storage & Durability P0 findings:
1. Unconditional `Timestamp::next()` panic on crafted `u64::MAX` WAL frames in `decode_wal_frame`, `frame_ts_at_window`, and `WalReader::step_active_frame`.
2. `u64::MAX` overflow/wraparound of manifest roll numbers (`MANIFEST-18446744073709551615`) and `FileId` allocation (`18446744073709551615.run` / `next_file_id = u64::MAX`) in `Checkpointer` and `ManifestV2::validate`.
3. `LsmColumnScan::next_chunk` / `slice` panic/infinite-loop on valid format-2 column runs containing row sequence `u64::MAX` (reject `last_seq == u64::MAX` in `GroupMeta::check_neighbours` and replace sentinel `u64::MAX` bound with `Option<u64>`).
4. `BlockCache` `u16` part overflow and key collision on wide column-primary tables (`>= 65,533` columns) in `part_of`, `BlockCache`, and `RunHandle::drop` (widen `part` to `u32`).
5. `ValueChunk::check_all` missing finite-float check on `JsonShredded` `Float64` subcolumns when `residual` is `None`.

## Outcome

Fixed all 5 Round 4 Storage & Durability P0 findings:
1. Added `Timestamp::checked_next` (`crates/rizzdb-core/src/ids.rs`) and used it in `decode_wal_frame` (`crates/rizzdb-log/src/codec.rs`), `WalReader::step_active_frame`, and `frame_ts_at_window` (`crates/rizzdb-log/src/wal.rs`) so crafted `u64::MAX` WAL frames return `Error::WalCorrupted` instead of panicking.
2. Changed `Checkpointer::next_number` to `Option<u64>`, rejected `next_file_id == u64::MAX` in `ManifestV2::validate` (`crates/rizzdb-log/src/manifest/entries.rs`), and guarded `Checkpointer::with`, `recovered`, `allocate`, `extend_lease`, `roll`, and `install` (`crates/rizzdb-log/src/checkpoint.rs`) with checked arithmetic returning `Error::CheckpointCorrupted` on exhaustion instead of panicking or wrapping around.
3. Replaced the `u64::MAX` sentinel bound in `LsmColumnScan::next_chunk`, `try_skip`, and `slice` (`crates/rizzdb-lsm/src/colscan/{mod,group}.rs`) with `Option<u64>`, eliminating panics/infinite loops on format-2 runs containing `seq == u64::MAX` while preserving full `0..=u64::MAX` `GroupMeta` span support.
4. Widened `BlockCache` chunk `part` keys, `part_of`, and `RunHandle::drop` eviction ranges from `u16` to `u32` (`crates/rizzdb-lsm/src/{cache.rs,run/fetch.rs,run/handle.rs}`), eliminating overflow/collisions on tables with `>= 65,533` columns.
5. Added finite-float validation for `JsonShredded` `Float64` subcolumns in `ValueChunk::check_all` (`crates/rizzdb-lsm/src/encoding/mod.rs`) even when `residual` is `None`.
- Added regression test `u64_max_manifest_file_id_and_mixed_wal_frame_rejected_without_panic` in `crates/rizzdb-log/src/checkpoint/v2_tests.rs`.
- Verified with `scripts/check-closeout.py --pre-push` (1,529/1,529 tests passed) and `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`.


