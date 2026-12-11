---
id: ISS-rsef
title: "Fix DROP INDEX vs compaction task panic, missing-WAL detection, and backup CRC checks"
status: done
priority: P0
milestone: MS-0021
depends: []
created: 2026-12-11
closed: 2026-12-11
---

# ISS-rsef — Fix DROP INDEX vs compaction task panic, missing-WAL detection, and backup CRC checks

## Goal

Reproduced P0 liveness defect and durability gaps from
[2026-12-11-claude.md](../reviews/2026-12-11-claude.md) (Finding 2 + Durability section):

1. `DROP INDEX` racing background compaction triggers `engine bug: no Index(IndexId(N)) tree` in
   `lsm/compact.rs`, permanently killing the table's background maintenance task until restart.
   Handle dropped trees gracefully during compaction with a concurrent DDL+writers regression test.
2. Opening a database whose WAL segments were all deleted silently opens at checkpoint state instead
   of returning corruption (`WalCorrupted`); reject an empty WAL segment set when the manifest
   expects an active tail.
3. Verify segment CRCs during online backup export so corrupt sealed segments cannot silently
   produce truncated exports.

## Outcome

Delivered as specified:

1. **Graceful `DROP INDEX` vs. background compaction (`crates/rizzdb-txn/src/lsm/compact.rs`):**
   - `compact_step`, `compact_level0`, and `install_compaction` now look up `root.version.get(tree)`
     non-panickingly, retire outputs and return cleanly when an index tree is detached mid-flight,
     and never poison `self.corrupt` for a dropped index.
   - Added a `Drop` implementation on `CompactionState` holding a `RetireQueue` so unconsumed
     compaction output files are retired even if `index_dropped` removes the tree while a stepped
     job is idle or active.
2. **Missing-WAL detection and crash-safe WAL/manifest ordering (`crates/rizzdb-log/src/wal.rs`,
   `crates/rizzdb-log/src/checkpoint.rs`, `crates/rizzdb-log/src/lib.rs`,
   `crates/rizzdb-log/src/recovery.rs`):**
   - `Durable::create` creates `wal-1` before `MANIFEST-1` via `bootstrap_with`, `new_segment`
     replaces an existing tail segment atomically via `wal-spare-*.spare` + `rename`, and
     `recovery::finish` creates the fresh WAL segment before acknowledging `StopBefore` quarantine
     reports (`.report -> .done`).
   - `recovery::replay` rejects an empty WAL segment set (when no quarantine report is pending)
     with `Error::WalCorrupted`.
3. **Backup sealed WAL CRC verification (`crates/rizzdb-log/src/wal.rs`,
   `crates/rizzdb-txn/src/backup.rs`):**
   - Added `wal::verified_frames_end` validating segment headers, `first_commit_ts > 0`, every
     frame length and CRC32C, and all-zero preallocated tails, and switched online backup to call
     it before exporting sealed segments.
   - Online backup rejects missing source WAL coverage when `min_replay_from < backup_ts` and
     writes a tracked empty tail segment when `chosen` is empty (`backup_ts == min_replay_from`).
4. **Tests & review:** added `drop_index_racing_background_compaction_does_not_panic_storage_task`,
   `opening_database_with_all_wal_segments_deleted_returns_wal_corrupted`, and
   `backup_verifies_sealed_wal_crcs_and_writes_empty_tail_segment`. Independent durability &
   concurrency review caught 6 concrete edge-case defects (leaked stepped compaction files,
   `TrivialMove` `open_run` race, `compact_level0` panic, dropped-index `self.corrupt` poisoning,
   `StopBefore` `.done`-before-WAL crash window, and backup partial-tail cleanup / missing-WAL
   guard); all 6 were fixed and re-verified.

Gate: local `scripts/check-closeout.py --fast` (1,377/1,377 `ci` tests) + `recovery_v2` crash
suites + final `scripts/check-closeout.py --pre-push` passed; hosted CI watched on push.
Friction / suggestions: none.

