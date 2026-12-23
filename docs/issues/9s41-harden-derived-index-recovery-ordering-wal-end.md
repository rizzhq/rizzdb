---
id: ISS-9s41
title: "Harden derived-index recovery ordering, WAL-end coverage, blob rollover, file retirement, verify, and lock order"
status: planned
priority: P0
milestone: MS-0044
depends: []
created: 2026-12-23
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
