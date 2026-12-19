---
id: ISS-5twg
title: "Whole-engine deterministic simulator with model oracle, fault injection, and liveness checks"
status: done
priority: P1
milestone: MS-0033
depends: [ISS-z1aa]
created: 2026-12-14
adrs: [ADR-0011, ADR-0041]
closed: 2026-12-19
---

# ISS-5twg — Whole-engine deterministic simulator with model oracle, fault injection, and liveness checks

## Goal

Our randomized tests each cover one layer (WAL recovery, MVCC histories, storage
differentials, crash loops) with fixed workloads. Production-grade systems (FoundationDB
simulation, TigerBeetle VOPR) instead run the *whole* engine under one seed for long
randomized histories with aggressive fault injection, check every result against a model, and
also check liveness (the system always makes progress after faults stop). RizzDB has no such
harness, and `MS-0025` replication will need one before its protocol code lands.

When this closes: the existing `SimExecutor` (`crates/rizzdb-txn/src/executor/sim.rs`, shipped in
`ISS-z1aa`) is expanded into a whole-engine simulator driving the full `rizzdb` engine across row
and column storage, out-of-row `.blb` blobs and GC, segmented bitmap/JSON/FTS indexes, chunked
transactions, row locks, backup, close/reopen, and crash/restart under live `SimVfs` fault
injection (torn writes, I/O/`fsync` errors, `ENOSPC`, bit-rot) with swarm-style randomized fault
and feature mixes per seed; results are checked against `rizzdb-model` (committed state, snapshot
reads, isolation via the existing SI checker); a liveness phase asserts progress after faults are
disabled; targeted `shuttle_` models cover concurrent blob GC vs. snapshots, chunked txn + row
locks, and run-metadata cache eviction; failures print a one-line `RIZZDB_SEED=` reproducer and a
minimized operation log; a short sweep runs in `nightly.yml` and longer sweeps run in a weekly
scheduled workflow. The design leaves a seam for a simulated network so `ISS-0021` replication can
join it.

## Outcome

- **Simulated network seam (`ADR-0011` amendment):** Added `SimNodeId`, `SimPacket`, and `SimNetwork`
  to `crates/rizzdb-txn/src/executor/sim.rs` (re-exported under `#[cfg(all(shuttle, not(loom), feature = "testing"))]`),
  supporting unidirectional partitions, healing, probabilistic drops, and bounded jitter driven solely
  by `SimExecutor`'s clock and RNG (`shuttle_sim_network_seam_delivers_and_heals_partitions`).
- **Targeted Shuttle concurrency & swarm models (`crates/rizzdb-txn`):** Added
  `shuttle_sim_whole_engine_swarm_faults_and_liveness` (`sim_history_tests.rs`) and three targeted
  PCT concurrency models (`shuttle_blob_gc_races_active_snapshots_and_reopen`,
  `shuttle_chunked_txn_races_row_locks_and_crash`,
  `shuttle_run_metadata_cache_eviction_races_readers_and_compaction` in `shuttle_tests.rs`), all
  passing in `0.34 s` under `RUSTFLAGS="--cfg shuttle -D warnings"`.
- **Whole-engine deterministic simulator (`rizzdb-experiment sim`):** Added
  `crates/rizzdb-bench/src/sim.rs` (gated under `feature = "verify"`), wired into
  `crates/rizzdb-bench/src/main.rs` (`--seeds`, `--ops`, `--first-seed`, `--jobs`, `--json`,
  honoring `RIZZDB_SEED=`) and fast CI smoke (`whole_engine_sim_smoke` in
  `crates/rizzdb-bench/tests/fast.rs`, `0.48 s` debug). Covers `RowStorage::Lsm` and
  `RowStorage::Column`, out-of-row `.blb` blobs + GC, ordered/bitmap/JSON/FTS indexes, chunked
  transactions, row locks, online backup, clean reopen, crash/restart, live `SimVfs` fault windows
  (`fail_writes`, `fail_syncs`, `ENOSPC`), bit-rot detection probes, `rizzdb-model` snapshot/SI
  oracle, post-fault liveness verification, and deterministic delta-debugging failure minimization.
- **CI workflows:** Added `sim` job (`>= 1M` ops) to `.github/workflows/nightly.yml` and weekly
  scheduled `.github/workflows/sim-weekly.yml` (`>= 10M` ops advancing `FIRST_SEED` per run).
- **Real engine defects caught & fixed (with deterministic regression tests):**
  1. `WalWriter::seal` (`crates/rizzdb-log/src/wal.rs`) skipped `sync_data()` on `untracked_dirty`
     segments (aborted chunked txns), causing online backup `Vfs::export` to fail on unsynced bytes
     (`seal_syncs_untracked_chunked_abort_for_backup_export`).
  2. `replay_chunked_commit` (`crates/rizzdb-log/src/recovery.rs`) omitted `target.derived_replay_from`,
     silently dropping chunked commits from bitmap, JSON bitmap, and FTS indexes when a table had
     flushed past `ts` (`chunked_commit_replays_into_derived_indexes_and_survives_seal_backup`).
  3. `WalWriter::seal` replaced the active WAL segment in place when `next <= first_commit_ts`
     (only untracked chunk/abort frames), risking clobbering in-flight chunked txn chunks and
     tripping `CheckedVfs` (`rename` after `sync` also fixed in `crates/rizzdb-store/src/checked_vfs.rs`).
- **Verification:** `release-checked` 1,000,000-op sweep (`--seeds 10 --ops 100000`) passed in
  `22.56 s` (`44,321 ops/s`, `52,045` commits, `29,927` conflicts, `27` crashes, `17` backups,
  `6` fault errors, `18` bit-rot probes, 0 failures); `ADR-0011` amended; `--pre-push` green.
