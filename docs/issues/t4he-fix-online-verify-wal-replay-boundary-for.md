---
id: ISS-t4he
title: "Fix online verify WAL replay boundary for checkpointed cross-segment chunked commits"
status: done
priority: P0
milestone: MS-0044
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-t4he — Fix online verify WAL replay boundary for checkpointed cross-segment chunked commits

## Goal

Fix a false-positive `VerifyFindingKind::WalCorrupted` in online `Engine::verify` (`crates/rizzdb-txn/src/verify.rs`) discovered by `nightly.yml` (`sim` seed `1272`, `lsm-tiny` `whole_engine_sim_smoke` seed `6782903344602154874`):

When a chunked transaction streams `KIND_TXN_CHUNK` into WAL segment `S1`, rolls over to `S2` right before `KIND_TXN_COMMIT` (at offset 28), and a subsequent checkpoint advances `manifest.min_replay_from()` past `commit_ts`, WAL cleanup legally deletes `S1` while `S2` remains the active tail segment. Online `Engine::verify` was passing `hold.wal_min_replay_from()` (which `Checkpointer::hold` lowers to `earliest_required_segment(min_replay_from + 1) - 1` strictly to pin WAL files against deletion) as the `after` replay cutoff to `verify_wal_segments` (`WalReader::new`). Because `hold.wal_min_replay_from() < commit_ts <= hold.min_replay_from()`, `WalReader` attempted to reassemble the already-checkpointed chunked commit in `S2` and reported `expected 1 chunks, found 0`.

Online `Engine::verify` must pass `hold.min_replay_from()` to `verify_wal_segments` (matching `backup.rs` and `verify_offline`) while continuing to pass `hold.wal_min_replay_from()` to the per-segment `verify_wal_segment_file` CRC loop so every pinned WAL segment (including covered chunk-holding segments for uncheckpointed commits) is still checksum-verified without racing concurrent WAL cleanup.

## Outcome

- Split `verify_wal_on_vfs` in `crates/rizzdb-txn/src/verify.rs` into `replay_from: Timestamp` (passed to `verify_wal_segments`, using `hold.min_replay_from()` online and `held.min_replay_from()` offline) and `pinned_wal_from: Timestamp` (used to filter per-segment `verify_wal_segment_file` checks against `FileHold`, using `hold.wal_min_replay_from()` online).
- Added deterministic regression test `verify_scrub::verify_online_accepts_checkpointed_cross_segment_chunked_commit_after_wal_cleanup` in `crates/rizzdb-txn/tests/fast/verify_scrub.rs`, proving both clean online verification after checkpoint + WAL cleanup of a cross-segment chunked commit and continued bit-rot detection in pinned earlier chunk segments of uncheckpointed commits.
- Verified the exact failing nightly reproducer `RIZZDB_LSM_TINY=1 RIZZDB_SEED=6782903344602154874 cargo nextest run -p rizzdb-bench --test fast whole_engine_sim_smoke` (passed in 0.97s) and `RIZZDB_LSM_TINY=1 cargo nextest run -p rizzdb-txn --test fast storage_robustness verify_scrub` (17/17 passed).
