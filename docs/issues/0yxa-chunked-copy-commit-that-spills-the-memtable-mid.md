---
id: ISS-0yxa
title: "True ADR-0081 chunked L0 publish/recovery, IntraL0 boundary safety, orphan txn_id monotonicity, and savepoint-compatible spill"
status: done
priority: P0
milestone: MS-0042
depends: []
created: 2026-12-21
adrs: [ADR-0081]
closed: 2026-12-22
---

# ISS-0yxa — True ADR-0081 chunked L0 publish/recovery, IntraL0 boundary safety, orphan txn_id monotonicity, and savepoint-compatible spill

## Goal

Addresses findings 1 (`DUR-1`), 8 (`DUR-3`), and 10 (16 MiB `pgwire` DML cap) of the
[2026-12-21 review](../reviews/2026-12-21-claude.md) together with the sibling chunked-commit,
LSM, WAL, and spill defects found in our codebase audit:

1. **True ADR-0081 direct sorted L0 run publish & recovery (fixes DUR-1):**
   Instead of streaming chunked mutations through the live dirty memtable via `spill_only` freezes
   (`crates/rizzdb-txn/src/lib.rs:1738-1881`), build sorted L0 runs (row/column + ordered index
   trees) directly from the spilled/in-memory write set outside `CommitGuard` (inspired by
   `refs/rocksdb/db/external_sst_file_ingestion_job.cc:888-1010` and `bulk_load_write`) and install
   them atomically in one `AddL0Runs` manifest edit — using the same path in crash recovery.
   Eliminates the `[older, c]` + `[c, c]` L0-order panic at `durable.rs:417`, the missed manifest
   install when the final batch auto-freezes, and memtable budget pollution. Also ensure shape
   errors on open/recovery return `Error::StorageCorrupted` rather than panicking.
2. **Boundary-aware `IntraL0` compaction & derived-index delta segments (siblings):**
   Inspired by `refs/rocksdb/db/compaction/compaction_picker_level.cc:956-1026`, ensure
   `Picker::intra_l0` never splits a group of same-timestamp L0 runs across a partial merge (which
   otherwise wedges compaction permanently with `CheckpointCorrupted` or panics `installed_locked`
   at `durable.rs:537`). Coalesce or allow single-ts chunked derived-index delta segments in
   recovery (`IndexSegmentsEntry::check`) and buffer/validate all chunks before mutating state
   under `InvalidRecordPolicy::StopBefore`.
3. **Orphan `TXN_CHUNK` `txn_id` monotonicity & WAL reader fixes (fixes DUR-3 + siblings):**
   Inspired by `refs/postgres/src/backend/access/transam/xlogrecovery.c:1927-1930`
   (`AdvanceNextFullTransactionIdPastXid`), advance `next_txn_id` in recovery past every valid WAL
   frame's `txn_id` including uncommitted `KIND_TXN_CHUNK` and `KIND_TXN_ABORT` frames. Fix
   `WalReader::frame_ts_at_window` (do not read `txn_id` as `Timestamp` for chunk/abort frames),
   fix `torn_group_window` for a torn non-timestamped chunk before `last_ts.next()`, and fix
   `publish_ready_or_chunked` / `collect_chunked_consumer_batches` so derived indexes do not
   materialize the entire chunked commit in RAM and subscriptions do not receive duplicate
   `commit_ts` `Record::Commit` records.
4. **Savepoint-compatible spilling (removes 16 MiB `pgwire` DML cap + fixes spilled undo bug):**
   Implement ADR-0081 sequence-numbered savepoints over `SpilledWriteSet` (inspired by
   `refs/duckdb/src/transaction/undo_buffer.cpp` and `refs/rocksdb/utilities/transactions/write_unprepared_txn.cc`),
   allowing `maybe_spill_before` to spill while savepoints are active so large `INSERT ... SELECT`,
   `UPDATE`, `DELETE`, and multi-statement explicit transactions over `pgwire` exceed 16 MiB
   within memory bounds. Fix `remove_write` (`txn/write.rs:142-153`) and `remove_own_key`
   (`txn/write.rs:397-414`) undo gaps on pre-savepoint spilled inserts and restore
   `total_write_bytes` in `SavepointMark`.

Reproducers: [`DUR-copy-midcommit-spill-brick.py`](../reviews/2026-12-21-claude/DUR-copy-midcommit-spill-brick.py),
[`DUR-orphan-chunk-probe.txt`](../reviews/2026-12-21-claude/DUR-orphan-chunk-probe.txt),
[`TXN-sql-dml-16mib-cap.py`](../reviews/2026-12-21-claude/TXN-sql-dml-16mib-cap.py).

When this closes: chunked commits of any size into tables with unflushed commits succeed over
`pgwire` (`COPY`, `INSERT ... SELECT`, `UPDATE`, explicit multi-statement transactions) in both
row and column storage, survive `SIGKILL` and orphan-chunk restart + `txn_id` reuse without
panicking or wedging `IntraL0` compaction, and regression tests cover every sibling scenario.

## Behavior

1. **Direct L0 run publish & recovery (`rizzdb-store`, `rizzdb-txn`, `rizzdb-log`):**
   - `LsmAuthority::build_chunked_runs` builds sorted L0 runs (`Tree::Rows` in ascending `RowId`
     order, plus each attached `Tree::Index(id)` via bounded-memory external merge sort supporting
     puts `Some(row_seq)` and tombstones `None`) directly on disk at `min_ts == max_ts == commit_ts`.
   - `LsmAuthority::install_chunked_runs` drains any pre-commit memtable (`< commit_ts`) via
     freeze + flush first, then installs all newly built L0 runs atomically (via `AddL0Runs` when
     live with an existing durable entry, else staging into `d.uninstalled` + `Version`), clears
     `row_cache` under `write_gen`, registers referenced blobs, and advances `applied = commit_ts`.
   - `LsmAuthority::install_flush` and `install_chunked_runs` return `Error::StorageCorrupted`
     instead of panicking on `Levels::new` shape errors.
   - `replay_chunked_commit` (`rizzdb-log/src/recovery.rs`) performs a bounded validate-only pass
     over all chunks before mutating `target`/`meta` (preserving atomicity under `StopBefore`), and
     `rizzdb-txn/src/recovery.rs` drains any pre-`ts` memtable + derived deltas before applying a
     chunked commit via direct L0 run staging.
2. **`IntraL0` & `IndexSegmentsEntry` single-ts safety (`rizzdb-lsm`, `rizzdb-log`):**
   - `Picker::intra_l0` expands any selected L0 range `start..end` backward/forward so it never
     cuts between two ts-tied runs (`l0[k].min_ts == l0[k+1].max_ts`).
   - `IndexSegmentsEntry::check` accepts adjacent single-ts delta segments (`d.min_ts == d.max_ts
     && prev_min == prev_max && d.min_ts == prev_max`), and derived recovery spill updates
     `seg.lower` after spilling.
3. **Orphan `TXN_CHUNK` `txn_id` monotonicity & WAL reader fixes (`rizzdb-log`, `rizzdb-txn`):**
   - `WalReader` tracks `max_seen_txn_id` across every valid frame (including `TxnChunk` and
     `TxnAbort` in both covered and active segments); recovery advances `meta.next_txn_id` above
     `max_seen_txn_id`.
   - `frame_ts_at_window` returns `0` records for `KIND_TXN_CHUNK` and `KIND_TXN_ABORT` without
     reading `txn_id` as a `Timestamp`.
   - `torn_group_window` allows `ts == torn` when a torn non-timestamped chunk frame precedes a
     same-group commit (`synced < torn`).
   - `publish_ready_or_chunked` sets `has_consumers = !section.subscriptions.is_empty()` only
     (avoiding full RAM materialization when only derived indexes exist), and chunked commits
     deliver a single `Record::Commit` per `commit_ts` (or coalesce) to subscriptions.
4. **Savepoint-compatible `SpilledWriteSet` (`rizzdb-txn`):**
   - Remove the `!self.savepoints.is_empty()` spill block in `maybe_spill_before` and the
     `!self.savepoints.is_empty()` `MAX_RECORD` cap in `check_write_budget`.
   - Pin unpinned open savepoints to exact `(spilled_write_runs, spilled_key_runs)` boundaries in
     `SpilledWriteSet` when a spill fires under active savepoints; restrict spill-run compaction to
     runs above the topmost savepoint boundary; truncate spilled runs past the target savepoint on
     `rollback_to`.
   - Fix `remove_write` and `remove_own_key` undo recording on previously spilled inserts/keys and
     save/restore `total_write_bytes` in `SavepointMark`.

## Tests

- Unit/fast tests in `rizzdb-lsm`, `rizzdb-log`, `rizzdb-txn`, and `rizzdb-server`:
  1. Chunked commit into a table with unflushed older commits (row & column storage), both live
     and after crash recovery (`DUR-copy-midcommit-spill-brick.py` scenario A & B).
  2. `IntraL0` compaction over L0 containing `[12..12, 11..11, 11..11, 10..10]` produces valid
     `check_shape` and never wedges.
  3. Orphan `TXN_CHUNK` frames after rollover + quiet reopen (non-preallocated WAL) advance
     `next_txn_id` and a subsequent chunked commit opens cleanly (`DUR-orphan-chunk-probe`).
  4. `frame_ts_at_window` ignores `KIND_TXN_CHUNK`/`KIND_TXN_ABORT`, and `torn_group_window`
     accepts a torn chunk preceding an unsynced commit.
  5. Savepoint-compatible spill: >16 MiB `INSERT ... SELECT`, `UPDATE`, and explicit multi-stmt
     `BEGIN ... COMMIT` over `pgwire` (`TXN-sql-dml-16mib-cap.py`), plus nested `SAVEPOINT` +
     spill + `ROLLBACK TO SAVEPOINT` + `remove_write`/`remove_own_key` on pre-savepoint spilled
     inserts.
  6. Derived-index recovery with multiple same-ts delta spills + `StopBefore` atomicity on
     corrupt chunk `k > 0`.

## Outcome

- Implemented direct sorted L0 run building and atomic installation for chunked commits
  (`ChunkedL0Builder` in `crates/rizzdb-store/src/lsm/chunked.rs`, `ADR-0081` amended), draining
  pre-commit memtables (`< commit_ts`), calling `vfs.sync_dir()` and `make_durable(commit_ts)`
  before durable `AddL0Runs` + `AddBlobs` install, and using the same staged direct-L0 path in
  crash recovery (`EngineReplay::begin_chunked_commit` / `finish_chunked_commit`). Removed the
  `Levels::new` panic in `install_flush`.
- Made `Picker::intra_l0` and L0 `Picker::rewrite` expand selected L0 ranges across same-timestamp
  run boundaries (`expand_l0_same_ts`), allowed adjacent single-ts derived delta segments in
  `IndexSegmentsEntry::check`, guarded mid-chunk recovery derived spills against base-segment
  `min_ts = 0` splits and lease-extension races, and made 2-pass `replay_chunked_commit` carry
  cross-sub-batch PK context (`ChunkPkState`) for atomic `StopBefore`.
- Advanced recovery `next_txn_id` past `WalReader::max_seen_txn_id` (covering orphan
  `KIND_TXN_CHUNK` and `KIND_TXN_ABORT` frames across covered and active segments), fixed
  `frame_ts_at_window` / `torn_group_window` for non-timestamped chunk/abort frames, and fixed
  `publish_ready_or_chunked` / `collect_chunked_consumer_batches` so derived indexes do not
  materialize chunked commits in RAM and subscriptions receive one dense-ts `Record::Commit`.
- Implemented savepoint-compatible spilling (`SpilledWriteSet::{spill_above, spill_no_compact,
  truncate_to, compact_above}` and `Txn::spill_with_savepoints`), lifted the 16 MiB `MAX_RECORD`
  cap for savepoint DML, restored `total_write_bytes` on rollback, and fixed `remove_write`,
  `remove_own_key`, and `insert_batch` undo gaps on spilled entries.
- Verification: independent fresh-agent durability review (9 defects caught and fixed), 7 new fast
  regression tests across `rizzdb-lsm`, `rizzdb-log`, `rizzdb-txn`, and `rizzdb-server`, plus full
  18/18 `scripts/check-closeout.py --pre-push` pass (`compat-smoke` skipped locally due to missing
  PG19/psycopg; verified by push CI).
