---
id: ISS-4vcv
title: "Chunk-aware WAL retention, online backup export, and pre-ack backup verification"
status: planned
priority: P0
milestone: MS-0042
depends: [ISS-0yxa]
created: 2026-12-21
---

# ISS-4vcv — Chunk-aware WAL retention, online backup export, and pre-ack backup verification

## Goal

Addresses finding 2 (`DUR-2`) of the [2026-12-21 review](../reviews/2026-12-21-claude.md) and its
sibling `Checkpointer` / recovery WAL-retention defects:

1. **Unified WAL retention floor for backup & cleanup (RocksDB `ComputeMinLogNumberToKeep` + PG `KeepLogSeg`):**
   Inspired by `refs/rocksdb/db/version_set.cc:7253-7320`, `refs/rocksdb/utilities/backup/backup_engine.cc:1254-1260`,
   and `refs/postgres/src/backend/access/transam/xlog.c:8955-8990`:
   - Separate `FileHold` (backup) from `WalHold` (in-flight / unflushed chunked commits) in
     `Checkpointer` so expired or active `WalHold`s do not spuriously block direct `bulk_load` via
     `has_active_holds()`.
   - When `Checkpointer::hold()` captures a backup hold, sample active chunk WAL spans *before*
     the manifest horizon and pin the effective earliest required WAL segment
     `min(hold.min_replay_from().next(), oldest_pinned_chunk_seg)`.
   - Export all WAL segments from that effective start through `backup_ts` in `backup.rs`.
2. **Fix tight-disk recovery cleanup order:**
   Apply `SegmentList::pin_chunk_span` *before* running tight-disk `checkpointer.cleanup()` in
   `crates/rizzdb-log/src/recovery.rs:1379-1411` so recovery never deletes an earlier chunk segment
   needed by a non-re-persisted chunked commit.
3. **Pre-ack backup verification:**
   Validate WAL chunk completeness (and manifest/file integrity via read-only inspection) on the
   exported backup before `BACKUP TO` returns success.

Reproducer: [`DUR-backup-chunked-copy.py`](../reviews/2026-12-21-claude/DUR-backup-chunked-copy.py).

When this closes: every acknowledged `BACKUP TO` across concurrent chunked commits, WAL segment
rollovers, and checkpoints opens and verifies cleanly, direct `bulk_load` is not spuriously
blocked by `WalHold`, and deterministic + server-level regression tests cover concurrent chunked
commits + checkpoints + backups.
