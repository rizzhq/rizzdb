---
id: ISS-9s41
title: "Harden derived-index recovery ordering, WAL-end coverage, blob rollover, file retirement, verify, and lock order"
status: done
priority: P0
milestone: MS-0044
depends: []
created: 2026-12-23
adrs: [ADR-0019, ADR-0051]
closed: 2026-12-23
---

# ISS-9s41 — Harden derived-index recovery ordering, WAL-end coverage, blob rollover, file retirement, verify, and lock order

## Goal

Fix eight confirmed storage, recovery, verification, and lock/shutdown safety defects surfaced by
the blind Red-Team audit, guided by Pebble (`refs/pebble/open.go`, `obsolete_files.go`,
`checkpoint.go`, `level_checker.go`, `db.go`), RocksDB (`refs/rocksdb/db/version_set.cc`
`files_to_quarantine_`, `db_impl.cc` `VerifyChecksumInternal`), PostgreSQL (`xlogrecovery.c`
`minRecoveryPoint`, `pruneheap.c` `GlobalVisState`), and FoundationDB (`Buggify.h`, `CodeProbe.h`):

1. **Derived-index recovery ordering (P0):** Do not call `end_replay(visible_ts)` /
   `gc.prune(visible_ts)` before Step 5a flushes table runs while derived indexes (`Bitmap`,
   `JsonBitmap`, `Fulltext`) still need pre-images (`ts - 1`) in Step 5b — a crash or `ENOSPC`
   between Step 5a and Step 5b currently causes permanent silent derived-index corruption.
2. **WAL-end coverage for `manifest.index_segments` (P0):** Include `plan.manifest.index_segments`
   in the `replay_from > end` WAL-end coverage check in `crates/rizzdb-log/src/recovery.rs`.
3. **64 MiB blob rollover failure handling (P0):** Record `writer.finish()` errors during
   `BLOB_FILE_TARGET_BYTES` rollover in `StagedBlobs::append_blob` (`crates/rizzdb-txn/src/blobs.rs`)
   into `self.torn_errors` so a subsequent commit cannot finalize `BlobRef`s to an unfinalized
   `.blb` file and brick future `Engine::open`.
4. **Quarantine/retire-queue `.seg` cleanup (P1):** Replace direct `vfs.remove` after ambiguous
   `install_edit` failures in `crates/rizzdb-txn/src/bitmap_segments.rs` with
   `c.retire_queue().retire(...)` (ADR-0036 Decision 5).
5. **Healthy column-primary & manifest-rollover `verify` false positives (P1):** Pin
   `MANIFEST-<n>` inside `HeldFile` (`crates/rizzdb-log/src/checkpoint.rs`) so concurrent manifest
   rollover cannot unlink it mid-`Engine::verify`, and resolve column-primary `.run` formats
   consistently after `DROP TABLE` and post-`.sys` `ALTER TABLE ADD COLUMN` in
   `crates/rizzdb-txn/src/verify.rs`.
6. **Lock-rank inversion & shutdown deadlock (P1):** Eliminate acquiring `rank::MAINTENANCE` inside
   `ChunkedL0Builder::finish` while callers hold `rank::BULK_GATE` or `rank::MAINTENANCE` during
   `publish_chunked_unlocked`, and drop `_gate = self.close.enter()` before `self.remove_rep(...)`
   in `EngineInner::finish_staged_jbm_build` (`crates/rizzdb-txn/src/json_bitmap.rs`).
7. **Deterministic `BUGGIFY` / `CODE_PROBE` & regression tests:** Add zero-prod-cost
   `#[cfg(feature = "testing")]` coverage probes and targeted `SimVfs` / concurrency tests proving
   Step 5a→5b crash safety, WAL truncation before `.seg` `replay_from`, blob rollover `ENOSPC` +
   commit rejection, `verify` across `DROP TABLE`/`ADD COLUMN`/manifest rollover, chunked drain
   under `BULK_GATE`, and JBM shutdown race.

## Outcome

Fixed all storage, recovery, verification, blob rollover, file retirement, and lock-order /
shutdown defects, amended `ADR-0019` and `ADR-0051`, and added zero-prod-cost `CODE_PROBE` /
`BUGGIFY` instrumentation in `crates/rizzdb-log/src/probe.rs`:

- **Derived-index recovery ordering (`ADR-0083`):** Added `DurableComponent::end_replay_at(visible_ts, prune_horizon)`
  across `LsmAuthority`, `RefAuthority`, `EphemeralTable`, and `FaultyAuthority`. `recovery::open`
  now preserves all row versions down to each table's earliest loaded derived-index `replay_from`
  across Step 5a table persistence (`end_replay_at` + `step5a_horizon`) and defers final pruning
  until after Step 5b's manifest install succeeds (keeping `lower` bounded by any tight-disk
  unflushed FTS delta).
- **WAL-end coverage (`rizzdb-log/src/recovery.rs`):** Included `plan.manifest.index_segments` in
  the `replay_from > end` WAL-end coverage check (`Error::WalCorrupted`).
- **Blob rollover & `finish_and_sync` error handling (`rizzdb-txn/src/blobs.rs`):** Recorded
  `writer.finish()` errors during both `BLOB_FILE_TARGET_BYTES` rollover and `finish_and_sync()`
  into `StagedBlobs::torn_errors` so subsequent commits can never finalize dangling `BlobRef`s.
- **Quarantine/retire-queue `.seg` cleanup (`ADR-0036`):** Replaced direct `vfs.remove` after
  failed `install_edit` in `bitmap_segments.rs` (`flush_oldest_frozen`, `merge_if_needed`,
  `flush_all_for_close`) and `txn/ddl.rs` (`pending_bitmap_builds`) with
  `c.retire_queue().retire(...)` + `c.cleanup()` inside `lock_manifest`.
- **`verify` manifest pinning & column-primary formats:** Pinned `manifest_n` inside `HeldFile`
  (`rizzdb-log/src/checkpoint.rs`) so concurrent manifest rollovers cannot unlink `MANIFEST-<n>`
  mid-`verify` or mid-backup; added historical `latest_table_def` / `latest_index_def` lookups and
  deferred all LSM row `.run` verification in `verify_offline` to post-WAL Step B so `DROP TABLE`
  and post-`.sys` `ADD COLUMN` produce zero false positives.
- **Lock-rank order, JBM shutdown & bulk-load/chunked WAL safety (`ADR-0019`, `ADR-0051`):**
  Introduced `rank::STORAGE_MAINT = 6` for `rizzdb-store` flush/compaction serializers, updated
  `CommitFence::enter_exclusive_manifest` to release `bulk_gate` before publishing/waiting on
  chunked commits, guarded direct `bulk_load` against in-flight chunked `WalHold`s via shared
  `bulk_gate` registration + `Checkpointer::has_in_flight_wal_holds()` (catching a live WAL gap
  bug exposed by the new concurrency stress test), and dropped `_gate` before `remove_rep` in
  `EngineInner::finish_staged_jbm_build`.
- **Verification:** Added `crates/rizzdb-txn/tests/fast/storage_robustness.rs` (7 tests covering
  every sub-item + 5x concurrency stress) and `checkpoint::v2_tests::file_hold_pins_manifest_across_rollover`,
  and passed full `scripts/check-closeout.py --pre-push` (all 18/18 checks).
