---
id: ISS-hxy9
title: "Delete the resident index writer and the sidecar lifecycle"
status: done
priority: P1
milestone: MS-0040
depends: [ISS-kbja, ISS-wwe3]
created: 2026-12-15
adrs: [ADR-0083]
closed: 2026-12-18
---

# ISS-hxy9 — Delete the resident index writer and the sidecar lifecycle

## Goal

Once all three index families are segments, delete the resident bitmap writer, the whole-snapshot `.idx` persistence, the sidecar state machine and the rebuild-when-stale path. Recovery after an unclean shutdown performs no full index rebuild.

## Outcome

Deleted the legacy resident bitmap index writer, whole-snapshot `.idx` persistence, synchronous representation handover framework, and `.fts`/`.jbm` sidecar lifecycle across `rizzdb-index` and `rizzdb-txn`:

- **Removed legacy modules (35 files):** deleted `rizzdb-index` resident writer/root/file/sidecar modules (`attach.rs`, `check.rs`, `codes.rs`, `file.rs`, `file_tests.rs`, `json_bitmap.rs`, `keep.rs`, `persist.rs`, `recovery.rs`, `root.rs`, `shared.rs`, `sync_rep.rs`, `testing.rs`, `testing/fixture.rs`, `writer.rs`, `writer/prune.rs`, `fts/{bulk,disk,wand,tests}.rs`) and `rizzdb-txn` sidecar/handover/legacy-index modules (`sidecar.rs`, `handover.rs`, `index/{maintain,loom_tests,tests/*}.rs`, `loom_read_guard/index.rs`, `sync_tests.rs`, `checkpoint_capture_tests.rs`, `index_file_engine_tests.rs`, `tests/fast/{maintenance,persisted_decisions}.rs`).
- **Unified segment lifecycle & durability fixes:** removed legacy `SyncReps`, `PersistState`, and `sweep_orphan_sidecars` from `EngineInner`, `checkpoint_capture.rs`, and `recovery.rs`; switched background segment maintenance (`unblock_gc_horizon`, `flush_oldest_frozen`, `merge_if_needed`) across all three segment stores to non-blocking `try_lock_io()`; drained `RetireQueue` (`manifest.cleanup()`) on the checkpoint no-op fast path and cleared segment readers in `BitmapSegmentStore::remove` (caught by Shuttle).
- **Oracles, fuzzers, and living docs:** upgraded `IndexVsScanOracle` FTS verification to native 64-bit `FtsDelta`/`FtsSnapshot`, `check_derived_files_with` and `CONTENT_FALLBACKS` to verify `manifest.index_segments` `.seg` files and segment load failure prefixes, `fuzz_{idx,jbm,fts}_bytes` and `fuzz/corpus/{idx,jbm,fts}_decoder` to fuzz and validate `.seg` decoders, and updated `docs/architecture.md` + `crates/rizzdb-index/Cargo.toml` + `ADR-0083`.
- **Verification:** `./scripts/check-closeout.py --pre-push` (13/13: 1,515/1,515 CI nextest, 13/13 Shuttle, 8/8 bench bins, clippy, rustdoc, experimental, loom, xtask), `rizzdb-txn --test slow` (30/30), release `--differentials` (313/313), `CRASH_CAMPAIGN_SEEDS=2 ./scripts/crash-campaign.py` (12/12). Independent review completed with all P1/P2/nit findings resolved.

