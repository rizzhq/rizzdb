---
id: ISS-4vcv
title: "Chunk-aware WAL retention, online backup export, and pre-ack backup verification"
status: done
priority: P0
milestone: MS-0042
depends: [ISS-0yxa]
created: 2026-12-21
closed: 2026-12-22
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

## Behavior

1. **Chunk-aware WAL retention & separated hold pools (`wal.rs`, `checkpoint.rs`, `commit.rs`):**
   - `SegmentList` exposes `pub fn pin_chunk_span`, `current_segment_first_ts`, and
     `earliest_required_segment(replayed_after)` which returns the minimum segment `first_commit_ts`
     across: (a) the segment currently covering `replayed_after` (protecting active segments that
     may receive chunks before a subsequent rollover), (b) all `in_flight_chunks`, and (c) all
     segments whose `max_chunk_commit_ts >= replayed_after`.
   - `Checkpointer` separates `file_holds` (`FileHold`, online backup) from `wal_holds` (`WalHold`,
     chunked transactions) so `Checkpointer::has_active_holds()` reflects only active `FileHold`s
     and never spuriously blocks direct `bulk_load`.
   - `Checkpointer::hold()` samples `SegmentList::earliest_required_segment(manifest_min.next())`
     first (no lock nesting), then locks `holds` to compute
     `wal_min_replay_from = min(manifest_min, seg_floor - 1, active_wal_hold_min)` and pins that
     floor on the `FileHold` (`FileHold::wal_min_replay_from()`).
   - `commit_chunked` computes `wal_pin_ts` from `wal_segments.current_segment_first_ts() - 1`
     so the active segment is pinned even before `append_chunk` acquires the WAL lock.
2. **Recovery chunk-pin ordering (`rizzdb-log/src/recovery.rs`, `rizzdb-txn/src/recovery.rs`):**
   - Both tight-disk recovery cleanup (`rizzdb-log/src/recovery.rs`) and step-5a post-table-persist
     cleanup (`rizzdb-txn/src/recovery.rs`) call `seg_list.pin_chunk_span(first_seg_ts, commit_ts)`
     for every `replayed.chunk_segment_pins` entry *before* `checkpointer.cleanup()`.
3. **Chunk-complete backup export & pre-ack verification (`backup.rs`, `wal.rs`):**
   - `backup_into` exports WAL segments starting from `hold.wal_min_replay_from().next()` through
     `backup_ts`.
   - Before writing `MANIFEST-<n>`, `backup_into` verifies read-only on `dest` that every file
     referenced by `dest_manifest` exists with exact length and runs
     `wal::verify_backup_wal(dest, hold.min_replay_from(), backup_ts)` (using `WalReader` to check
     headers, CRCs, chunk counts `0..chunk_count`, `chunks_crc`, zero torn tail, and exact
     continuity through `backup_ts`). After writing `MANIFEST-<n>`, it verifies the manifest decodes
     via `newest_valid_manifest`. Any failure cleans up `dest` and returns an error.

## Tests

- `rizzdb-log` unit tests (`wal.rs`, `checkpoint/edit_log_tests.rs`):
  1. `SegmentList::earliest_required_segment` covers active-segment, in-flight chunk, and committed
     chunk-span cases.
  2. `Checkpointer`: `WalHold` does not trigger `has_active_holds()`, while `FileHold` does;
     `Checkpointer::hold()` captures active chunk spans and `WalHold` floors into
     `wal_min_replay_from()`, keeping older chunk segments protected across concurrent checkpoints.
- `rizzdb-txn` fast integration tests (`tests/fast/backup.rs`, `tests/fast/chunked_txn.rs`):
  3. Deterministic `DUR-backup-chunked-copy` scenario (row & column storage): chunked commit
     spanning WAL rollover + concurrent checkpoint advancing `min_replay_from` + `BACKUP TO`
     (both when chunked commit is in-flight during `BackupPoint::Held` and when already committed
     before `BackupPoint::Held`); backup opens, verifies cleanly, and contains exact rows.
  4. Active `WalHold` (in-flight or post-commit unflushed chunked commit) does not block direct
     `bulk_load` (while active `FileHold` still falls back to WAL-logged commits).
  5. Pre-ack backup verification rejects a corrupted/incomplete WAL backup before returning `Ok`
     and cleans up `dest`.
  6. Tight-disk recovery with a chunked commit spanning segments preserves earlier chunk segments
     across tight-disk cleanup and reopens cleanly.

## Outcome

- Implemented unified chunk-aware WAL retention across `SegmentList`, `Checkpointer`, `commit_chunked`,
  recovery cleanup, and online `backup_into`:
  - `SegmentList::earliest_required_segment` pins the earliest WAL segment required by the active
    covering segment, in-flight chunk writes, or committed chunk spans crossing the manifest horizon.
  - `Checkpointer` separates `file_holds` (`FileHold`) from `wal_holds` (`WalHold`), keeping
    `has_active_holds()` strictly scoped to backup holds so direct `bulk_load` is never spuriously
    blocked by `WalHold`, while `Checkpointer::hold()` pins `wal_min_replay_from` across all active
    chunk spans and `WalHold`s.
  - `commit_chunked` pins from `current_segment_first_ts() - 1` before appending chunk 0.
  - Both `rizzdb-log/src/recovery.rs` and `rizzdb-txn/src/recovery.rs` apply
    `SegmentList::pin_chunk_span` for replayed chunked commits before running cleanup.
  - `backup_into` exports WAL starting at `hold.wal_min_replay_from().next()` and performs pre-ack
    read-only file-length, WAL chunk-completeness (`verify_backup_wal`), and post-write manifest
    decode verification, cleaning up `dest` on any failure.
- Verified with fresh-agent durability review (zero critical/high findings; all 4 polish items
  addressed), 28 targeted backup/WAL/recovery tests, and full `scripts/check-closeout.py --pre-push`.
- Friction / suggestions: logged 1 entry in `docs/suggestions.md` (two `rizzdb::suite facade_and_server`
  tests hit the 5s `nextest --profile ci` timeout under heavy parallel CPU load; pass in ~0.40s in
  isolation).


