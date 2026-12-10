---
id: ISS-0043
title: "Format & memory caps"
status: done
priority: P2
milestone: MS-0009
depends: [ISS-0039]
split-from: ISS-0039
created: 2026-12-03
adrs: [ADR-0014, ADR-0034, ADR-0036]
closed: 2026-12-10
---

# ISS-0043 — Format & memory caps

## Goal

- 64 MiB manifest snapshot limit, bitmap value-code reclamation/cap, per-row-group byte bound,
  conflict-table / index-root / key-log accounting under `memory_budget`, streaming WAL
  replay.

## Behavior

1. **Hard 64 MiB manifest snapshot limit (`rizzdb-log`):**
   - Add `ManifestV2::encoded_len(&self) -> usize` computing the exact snapshot frame byte length in
     `O(entries + runs)` without allocating a snapshot buffer (`debug_assert_eq!` against
     `serialize` in `ManifestV2::encode`).
   - Enforce `max_manifest_len` (default `MAX_MANIFEST_LEN = 64 MiB`, overridable via a
     `testing`-only setter on `Checkpointer`) **before** writing any edit frame or rolling in
     `Checkpointer::install_edit` and `Checkpointer::install`. If the resulting snapshot would
     exceed the cap, restore `current` in memory, write nothing to disk (keeping the open manifest
     log healthy and rollable), and return `Error::Unsupported` instead of making an unrollable
     manifest state durable or misreporting it as `CheckpointCorrupted`. Edits that shrink or keep
     the snapshot within the cap (e.g., compactions merging runs, `RemoveTable`) continue to
     succeed and roll cleanly.
2. **Streaming WAL replay & bounded segment probes (`rizzdb-log`):**
   - Replace whole-segment `read_all()` + `Vec<WalEntry>` buffering in `WalReader`, `recovery::replay`,
     `WalReader::count_remaining_frames`, and `checkpoint::holds_data` with windowed `read_at`
     streaming (`1 MiB` window expanding only for frames `> 1 MiB` up to `FRAME_HEADER + MAX_RECORD`)
     and frame-by-frame entry iteration (`WalReader::next_entry`), preserving all format-classifier,
     header, contiguity, zero-tail, torn-header, torn-group (`ADR-0023` decision 5), and
     `InvalidRecordPolicy::StopBefore` rules while keeping `WalReader::next_segment` and `read_wal`
     working on top of the streaming reader.
3. **Bitmap value-code reclamation & non-panicking cap (`rizzdb-index`, `rizzdb-txn`):**
   - Track exact per-code reference counts across `LatestValues` and `dirty_values` in `ValueCodes`
     / `PositionState`. When a value code's reference count reaches `0` (and its bitmap is absent
     from `PositionRoot::bitmaps`), free its `Value` slot, remove its `by_hash` entry and
     `string_bytes`, and return the code to a `BTreeSet<u32>` free list (`pop_first` reuses the
     lowest free code first so `LatestValues` avoids unnecessary widening under churn).
   - Expose `EngineConfig::max_index_codes` (default `16_777_216`, overridden by
     `TestHooks::max_index_codes` when lowered in tests) and switch `IndexWriter::build_from`,
     handover catch-up/attach, and live commit `SyncWriter` apply to fallible `try_intern` /
     `try_apply_private` so hitting the code cap disconnects/fails the index attempt cleanly
     without panicking.
4. **Per-row-group byte bound (`rizzdb-lsm`, `rizzdb-txn`):**
   - Add `MAX_GROUP_BYTES = 64 MiB` (enforced at directory decode in `GroupMeta::check_local` with
     checked chunk-length summation) and `max_group_bytes` on `GroupBounds`, `RunOptions`, and
     `LsmConfig` (`16 MiB` standard, `16 KiB` tiny, validated to satisfy
     `1 <= shallow group_bytes <= deep group_bytes <= max_group_bytes <= MAX_GROUP_BYTES`).
   - Update `GroupBuilder::close_before` (calling `self.estimate()` at most once per entry) so a
     non-empty group whose estimate reaches `max_group_bytes` inside a single sequence closes with
     `Close::Continuation` (`continued` / `continues`), bounding single-sequence group size while
     still admitting single oversized rows into 1-entry groups.
5. **`ConflictTable`, `IndexRoot`, and `KeyLog` accounting under `memory_budget` (`rizzdb-lsm`, `rizzdb-txn`):**
   - Account `KeyLog` memtable bytes explicitly (`KeyLogRoot::heap_bytes` including chunk/run header
     allocations, `StorageCounters::key_log_total` / `LsmStats::key_log_bytes`, online index
     backfill buffer accounting, and `Drop for LsmAuthority` releasing remaining `memtable_bytes` and
     `key_log_bytes` when tables are reaped or the engine drops).
   - Maintain incremental `O(1)` `ConflictTable::heap_bytes()` across `record`, `record_bulk_load`,
     and `prune`, mirrored to `StorageCounters::conflict_bytes` (`LsmStats::conflict_bytes`).
   - Cache published `IndexRoot` + writer table bytes atomically per bitmap index (`IndexShared`)
     and include `FtsStore` and `JsonBitmapStore` resident bytes in `RepresentationBytes` and
     `StorageCounters::index_bytes`.
   - Enforce unified `memory_budget` pressure: when resident non-cache structures
     (`conflict_bytes + index_bytes + metadata_bytes`) exceed their `memory_budget / 4` share,
     dynamically trim `BlockCache`'s effective capacity (evicting excess cached blocks immediately)
     and tighten the effective write-buffer threshold (floored at `memtable_bytes()` so stalls are
     always clearable by flushing non-empty memtables) while scaling up `ConflictTable::prune`
     batches under conflict-table pressure.

## Tests

- `rizzdb-log` unit & suite tests:
  - `ManifestV2::encoded_len` exactness across system, full-state, multi-level LSM + index trees,
    and derived entries; `Checkpointer::install_edit` / `install` refusing snapshot-overflowing
    edits with `Error::Unsupported` while leaving the log rollable and accepting subsequent
    shrinking edits.
  - Streaming `WalReader::next_entry`, `holds_data`, and `recovery::replay` bounded-read tests on
    `SimVfs` verifying whole preallocated segments are not read at once and torn headers, torn
    groups, zero tails, and `StopBefore` behave identically to `read_wal`.
- `rizzdb-index` & `rizzdb-txn` unit/fast tests:
  - `ValueCodes` reclamation under insert/update/delete + prune churn (reusing low codes without
    widening `LatestValues` or hitting `max_index_codes`, and shrinking `string_bytes`), plus
    non-panicking code-cap disconnect/build refusal when live distinct values exceed `max_index_codes`.
  - `GroupBuilder` and column-primary `Engine` flush/compaction/point-read/scan tests with many
    large MVCC versions of a single `RowId` splitting across `continued`/`continues` row groups at
    `max_group_bytes`, plus `GroupMeta` rejection above `MAX_GROUP_BYTES`.
  - `ConflictTable::heap_bytes`, `KeyLog` + `DropTable` memtable accounting, `IndexRoot` +
    `Fts`/`JsonBitmap` representation accounting, `BlockCache` eviction under resident overage, and
    tightened effective write-buffer freeze/stall behavior under `memory_budget`.

## Outcome

- **Hard 64 MiB manifest snapshot limit (`rizzdb-log`, `ADR-0036`):** Added zero-allocation `ManifestV2::encoded_len(&self) -> usize` (`debug_assert_eq!` against `serialize` plus pre-allocation cap check in `ManifestV2::encode`) and enforced `max_manifest_len` (default `MAX_MANIFEST_LEN = 64 MiB`) in `Checkpointer::install_edit` and `Checkpointer::install` before writing any edit frame or rolling, restoring `current` cleanly and returning `Error::Unsupported` while leaving the open manifest log healthy and rollable for shrinking edits.
- **Streaming WAL replay & bounded probes (`rizzdb-log`):** Replaced whole-segment `read_all()` + `Vec<WalEntry>` buffering with windowed `read_at` streaming (`1 MiB` window expanding only for frames `> 1 MiB` up to `FRAME_HEADER + MAX_RECORD`) across `WalReader::next_entry`, `file_holds_data`, `checkpoint::holds_data`, `count_remaining_frames`, and frame-by-frame `recovery::replay`, preserving all format-classifier, torn-header, torn-group (`ADR-0023`), zero-tail, and `StopBefore` rules.
- **Bitmap value-code reclamation & non-panicking cap (`rizzdb-index`, `rizzdb-txn`):** Added exact per-code reference counting across `LatestValues` and `dirty_values` in `ValueCodes` with a `BTreeSet<u32>` free list reusing the lowest freed codes first (preventing `LatestValues` bit-width widening and reclaiming `string_bytes` under churn), verified by `IndexWriter::check_rules_at`; exposed `EngineConfig::max_index_codes` (`16_777_216` default, overridden by `TestHooks::max_index_codes` in tests) and switched build, handover catch-up, and live commit `SyncWriter` apply to fallible `try_intern` / `try_apply_private` so hitting the code cap disconnects/fails the index attempt cleanly without panicking.
- **Per-row-group byte cap (`rizzdb-lsm`, `rizzdb-txn`, `ADR-0034`):** Enforced `MAX_GROUP_BYTES = 64 MiB` at directory decode (`GroupMeta::check_local`), added validated `max_group_bytes` on `GroupBounds`, `RunOptions`, and `LsmConfig` (`16 MiB` standard, `16 KiB` tiny), updated `GroupBuilder::close_before_with_bytes` + `entry_bytes_hint` / `columns_entry_bytes_hint` (including chunk framing and `FOR` bit-width widening upper bounds while calling `estimate()` at most once per entry) to split single-sequence hot rows with `Close::Continuation` before exceeding `max_group_bytes`, and enforced single-row `MAX_RECORD` bounds in direct-run `bulk_load_write`.
- **Unified `memory_budget` accounting (`rizzdb-lsm`, `rizzdb-txn`, `ADR-0014`):** Added full `KeyLogRoot::heap_bytes()`, `BackfillCharge` RAII accounting for active online ordered-index backfill sort buffers, and `Drop for LsmAuthority` counter cleanup; added `O(1)` incremental `ConflictTable::heap_bytes()` (with 4× prune-batch scaling under pressure), `O(1)` atomic `IndexRoot` + `FtsStore` + `JsonBitmapStore` resident byte caching (`RepresentationBytes::{fts, json_bitmap}`, `LsmStats::{key_log_bytes, conflict_bytes, index_bytes, effective_write_buffer_bytes}`), dynamic `BlockCache::set_effective_capacity` eviction, and tightened `effective_write_buffer_bytes` with multi-table `Stall::Budget` wake rotation.
- **Verification:** Independent adversarial subagent review (all 5 findings resolved with regression tests), `scripts/check-closeout.py --fast` (`1359/1359` tests), standalone per-crate `cargo check`, `RIZZDB_LSM_TINY=1`, `RIZZDB_STORAGE=column`, crash-recovery differential tests, and `cargo xtask count-lines`.
