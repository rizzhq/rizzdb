---
id: ISS-fv1n
title: "Stateful operation-sequence tests and configuration-permutation metamorphic storage test"
status: done
priority: P1
milestone: MS-0033
depends: []
created: 2026-12-14
closed: 2026-12-19
---

# ISS-fv1n — Stateful operation-sequence tests and configuration-permutation metamorphic storage test

## Goal

`proptest` is used in ~38 test files, but none generates *sequences of operations* with
shrinking (stateful / model-based testing), which is where storage bugs live: open, write,
compact, crash, recover, read. Storage-mode differentials compare `reference`/`lsm`/`column`,
but configuration knobs are only flipped globally (`RIZZDB_LSM_TINY=1`, `RIZZDB_STORAGE=column`),
unlike Pebble's metamorphic test that runs one operation sequence across many randomized
configurations and compares outputs.

When this closes: stateful sequence tests (with crash/reopen operations interleaved) cover the
`rizzdb-lsm` / `rizzdb-store` layer, the WAL/manifest recovery path, and the `Txn` API against
`rizzdb-model`, shrinking to minimal operation sequences; a metamorphic test runs each generated
sequence across randomized engine configurations (memtable/block/run sizes, compaction triggers,
blob out-of-row thresholds, metadata cache shares, spill budgets, cache sizes, row/column storage,
sync modes) and asserts identical observable results; cheap cases run in `[profile.ci]`, sweeps in
`tests/diff/`; seeds reproduce via `rizzdb-seed`. Study: Pebble's `internal/metamorphic`
(CockroachDB), `refs/rocksdb/tools/db_crashtest.py`.

## Outcome

- Added shrinking stateful operation-sequence `proptest` suites across all three storage/durability
  layers (reproducing & shrinking to minimal operation sequences via `rizzdb_seed::proptest_config()`):
  - `crates/rizzdb-lsm/tests/fast/stateful_sequence.rs`: flushes, multi-level compactions, snapshot
    pins / tombstone GC horizons, and `SimVfs::crash` reopens verified against an MVCC model
    (`0.05 s` in `[profile.ci]`).
  - `crates/rizzdb-log/tests/suite/stateful_recovery.rs`: `MirroredDurable` WAL commits, segment
    rolls, checkpoints, torn unsynced tails, clean reopens, and `SimVfs::crash` recovery (`0.14 s`
    in `[profile.ci]`).
  - `crates/rizzdb-txn/tests/fast/stateful_sequence.rs`: `Txn` API operations (point upserts,
    out-of-row `.blb` blobs, multi-row chunked writes, aborted txns, pinned MVCC snapshots,
    `checkpoint`, `maintain`, clean reopens, and `SimVfs::crash` recovery) verified against
    `rizzdb-model` on both `RowStorage::Lsm` and `RowStorage::Column` (`0.34 s` / `0.41 s`).
- Added Pebble-style configuration-permutation metamorphic storage harness
  `crates/rizzdb-txn/tests/metamorphic_harness/mod.rs` running one deterministic operation sequence
  (ordered + bitmap indexes, `.blb` blobs, chunked txns, snapshots, checkpoints, maintenance, and
  clean/crash reopens) across randomized `EngineConfig` permutations (`row_storage`, `memtable_bytes`,
  `block_bytes`, `run_target_bytes`, `level_base_bytes`, `l0_trigger`, `l0_overlap_ratio`,
  `bloom_bits_per_key`, `block_cache`, `scan_chunks`, `row_cache_bytes`, `max_open_runs`,
  `manifest_roll_min`, `group_entries`/`group_bytes`/`cluster_bytes`, `inline_value_threshold`,
  `write_set_spill_bytes`, `stream_batch_rows`, `MemoryShares`, `segment_size`, and
  `Durability::Sync`/`Async`), wired into `crates/rizzdb-txn/tests/fast/metamorphic_smoke.rs`
  (`0.39 s` / `0.46 s` in `[profile.ci]`) and `crates/rizzdb-txn/tests/diff/stateful_metamorphic.rs`
  (24 seeds × 5 configs = 120 runs in `4.29 s` under `release-checked`).
- **Real engine bugs caught and fixed on first run (with deterministic regression tests):**
  1. **P0 chunked WAL rollover durability bug (`ADR-0081`, `crates/rizzdb-log/src/wal.rs`):**
     `WalWriter::write_untracked` appended `KIND_TXN_CHUNK` without advancing `appended_through`,
     causing subsequent segment rollover to skip `sync_data()` when `durable >= appended_through`;
     after a crash, the chunk vanished while `KIND_TXN_COMMIT` in the new segment survived
     (`WalCorrupted`). Fixed via `WalWriter::untracked_dirty` + `WalShared::sync_force` /
     `sync_for_rollover`, pinned by `chunked_commit_rollover_syncs_preceding_chunk_segment_before_crash`.
  2. **Bloom filter self-corruption on `bloom_bits_per_key = 0` (`crates/rizzdb-lsm/src/bloom.rs`):**
     `BloomFilter::build` produced a 64-bit filter even for >64 distinct keys while `RunHandle::open`
     enforced `filter.bits() >= distinct_keys` (`StorageCorrupted`). Clamped `bits_per_key.max(1)`
     (matching `probes(0) == 1`) with regression coverage in `bloom::tests::probe_counts_follow_bits_per_key`.

