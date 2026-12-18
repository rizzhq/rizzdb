---
id: ISS-eb22
title: "Evictable Bloom filters and block indexes"
status: done
priority: P1
milestone: MS-0041
depends: [ISS-gb38]
created: 2026-12-15
adrs: [ADR-0014]
closed: 2026-12-18
---

# ISS-eb22 — Evictable Bloom filters and block indexes

## Goal

Each open run pins its Bloom filter, block index and group directory, so resident memory grows linearly with data. Read run metadata through the cache so it can be evicted.

## Behavior

- `RunHandle` pins only constant-size descriptors (`RunProps`, `RunMetaLoc` with per-section file offsets, lengths, CRC32C checksums, block count, data bytes, and grouped flag) when attached to a `BlockCache` via `RunHandle::with_cache`. Standalone cache-less handles keep their metadata pinned in memory as before.
- `RunHandle::open_format` continues to validate the entire meta region (`meta_crc`, index, Bloom filter, properties, and format-2 group directory) once at open, recording each section's CRC32C.
- When `with_cache` is attached, `RunHandle` drops its pinned `Index`, `BloomFilter`, and `GroupDir` (`metadata_bytes()` drops to O(1) constant bytes per run) and reads them on demand through `BlockCache` (`Entry::Meta`, sharing the same sharded LRU and `MemoryClass::Cache` slot as data blocks and chunks) under disjoint reserved part keys (`META_PART_INDEX`, `META_PART_FILTER`, `META_PART_DIR`).
- On a metadata cache miss, `RunHandle` reads the exact section bytes from the run file, verifies length and per-section CRC32C (surfacing `Error::StorageCorrupted` on disk bit-rot), decodes the section, and inserts it into `BlockCache` unless `fill_cache == false` (isolated cursors and uncached `get_sorted_with_cache` peek without inserting).
- `BlockCache` exposes `get_meta`, `peek_meta`, `insert_meta`, `evict_all_of_file`, and `CacheStats::{meta_hits, meta_misses, meta_inserts, meta_entries, meta_bytes}` while keeping `hits`/`misses`/`inserts`/`blocks` scoped to data blocks/chunks.
- `Drop for RunHandle` calls `BlockCache::evict_all_of_file` (in-memory scan across shards, zero disk I/O), evicting all data blocks, chunks, and cached metadata for the retired run.
- Hot paths (`get_sorted*`, `RunCursor`, `LsmColumnScan` `GroupSource`, `multi_point_read_columns`) hoist `Arc<Index>`, `Arc<BloomFilter>`, and `Arc<GroupDir>` once per run to avoid repeated cache locks, and `RunHandle::{is_grouped, group_count, block_count, data_bytes}` remain O(1) with zero I/O.

## Tests

- Unit tests in `crates/rizzdb-lsm/src/cache.rs` verifying `Entry::Meta` LRU eviction alongside data blocks, `meta_*` stats accounting, `MemorySlot` tracking, and `evict_all_of_file`.
- Integration tests in `crates/rizzdb-lsm/tests/fast/run_format.rs` and `crates/rizzdb-lsm/tests/fast/row_groups.rs` verifying:
  - `metadata_bytes()` stays O(1) per run with `BlockCache` attached across many open runs (both entries-format and column-format runs);
  - Bloom filter, block index, and group directory are evicted under tight `BlockCache` capacity and reloaded cleanly on miss with exact query results;
  - Bit-rot in an evicted filter, index, or directory section is caught on reload as `Error::StorageCorrupted`;
  - `Drop for RunHandle` evicts all cached metadata and data blocks without disk I/O;
  - Isolated cursors and `get_sorted_with_cache(..., fill_cache = false)` leave `cache.used_bytes() == 0`.
- Existing `rizzdb-lsm`, `rizzdb-txn`, and `--differentials` suites pass without regression.

## Outcome

- Made run block indexes, Bloom filters, and format-2 group directories evictable through `BlockCache` (`Entry::Meta`, `META_PART_INDEX`/`META_PART_FILTER`/`META_PART_DIR`, `CacheStats::meta_*`, `evict_all_of_file`), reducing `RunHandle::metadata_bytes()` to O(1) descriptor state when attached to a cache (`ADR-0014` amended, `docs/architecture.md` updated).
- Verified per-section CRC32C and full decoder validation on every metadata cache-miss reload, zero-I/O `Drop for RunHandle` eviction, O(1) zero-I/O `is_grouped`/`group_count`/`block_count`/`data_bytes`, hoisted metadata handles across `RunCursor`, `get_sorted*`, `GroupSource`, and `multi_point_read_columns`, and non-inserting peeks for isolated cursors and uncached `get_sorted_with_cache`.
- Independent diff review caught and fixed hoisted `GroupDir` in `RunCursor` (`load_dir_with_index` avoiding O(G²) reloads), `fill_cache` propagation in `Touched`, non-I/O peeks in `hint_ahead`/`block_if_cached`, and shard-locked `adjust_used_bytes`.
- Verified with unit tests, integration tests (`run_format`, `row_groups`), release differentials (313/313 passed), and `--pre-push`.

