---
id: ISS-0yxa
title: "True ADR-0081 chunked L0 publish/recovery, IntraL0 boundary safety, orphan txn_id monotonicity, and savepoint-compatible spill"
status: planned
priority: P0
milestone: MS-0042
depends: []
created: 2026-12-21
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
