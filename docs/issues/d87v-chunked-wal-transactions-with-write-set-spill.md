---
id: ISS-d87v
title: "Chunked WAL transactions with write-set spill"
status: done
priority: P1
milestone: MS-0039
adrs: [ADR-0081]
depends: []
created: 2026-12-15
closed: 2026-12-17
---

# ISS-d87v — Chunked WAL transactions with write-set spill

## Goal

Implement the multi-record transaction ADR: a transaction larger than one WAL record writes chunks and a final commit record, and its write set spills to a private file above a memory threshold. A 10M-row `UPDATE` and an equally large `INSERT ... SELECT` commit, survive a crash at every operation, and stay within the memory budget.

## Outcome

Implemented chunked WAL transactions and private write-set spill per `ADR-0081`:

- **WAL & recovery (`rizzdb-log`):** Bumped segment format to 8 and payload format to 7; added `KIND_TXN_CHUNK` (≤ 4 MiB, non-timestamped), `KIND_TXN_COMMIT` (timestamped with `chunk_count` and `chunks_crc`), and `KIND_TXN_ABORT`. Added `WalAppender` for off-commit-lock chunk/abort appends, `WalHoldPool` / `WalHold` for pinning WAL segments across in-flight and unflushed chunked commits, streaming `replay_chunked_commit` (including scanning covered format-8 segments for chunks and discarding uncommitted chunks at EOF), and automatic `txn-spill-*.tmp` leftover cleanup in `Checkpointer::remove_leftovers`.
- **Write-set spill & chunked commit (`rizzdb-txn`):** Added `EngineConfig::{write_set_spill_bytes, max_transaction_bytes}` and `SpilledWriteSet` (`SpillRun` + `KeySpillRun` with 64 KiB blocks, sparse index, and auto-merge above 8 runs) wired through all read-your-writes paths. Added `ConflictTable::{ChunkedCommitConflict, record_chunked, find_chunked_conflict}` (per-table `RoaringBitmap` + key-table marker for O(concurrent commits) validation and O(1) commit-lock recording). Implemented `Txn::commit_chunked`, `LsmAuthority::apply_chunk` with `spill_only` intermediate freezes (installing all L0 runs in one atomic manifest edit on the final chunk), and `publish_chunked_unlocked` flushing frozen memtables outside `CommitGuard`.
- **Streaming SQL DML (`rizzdb-exec`):** Added `IdSpillBuffer` and `RowSpillBuffer` backed by the engine `Vfs` (`txn-spill-*.tmp`), `SelectPlan::for_each_id`, and bounded-memory streaming paths in `Update::run` and `Insert::run` (`INSERT ... SELECT`).
- **Verification:** Added `crates/rizzdb-txn/tests/fast/chunked_txn.rs` covering write-set spill + >8 run merge + read-your-writes + tombstones, interleaved commits and FCW conflicts, >16 MiB chunked commit + >4 MiB single-row rejection, and `SimVfs` crash-at-every-operation atomicity and spill-file cleanup across chunked `INSERT` and `UPDATE`. Passed `./scripts/check-closeout.py --pre-push`.

