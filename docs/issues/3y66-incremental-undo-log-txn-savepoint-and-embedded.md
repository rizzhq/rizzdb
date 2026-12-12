---
id: ISS-3y66
title: "Incremental undo-log Txn::savepoint and embedded INSERT RETURNING statement atomicity"
status: done
priority: P1
milestone: MS-0028
depends: []
created: 2026-12-12
closed: 2026-12-12
---

# ISS-3y66 — Incremental undo-log Txn::savepoint and embedded INSERT RETURNING statement atomicity

## Goal

Findings 12 and 13 (part 1) of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md).
`Txn::savepoint` (`crates/rizzdb-txn/src/txn/mod.rs`) deep-clones the entire transaction write set
and conflict/key-ref sets on every statement, causing $O(N^2)$ per-statement cost inside explicit
transactions (8,000 single-row `UPDATE`s take 4.7 s vs 0.8 s on PostgreSQL). To work around that
overhead, single-row `INSERT ... RETURNING` skipped statement savepoints, leaving a written row in
an open embedded transaction if evaluating `RETURNING` fails.

Replace deep-clone savepoints with an incremental undo-log ($O(1)$ savepoint creation/release,
$O(\Delta)$ rollback proportional only to mutations since the savepoint), remove the unsafe
single-row `INSERT ... RETURNING` savepoint bypass, and add linear-scaling + embedded
`INSERT ... RETURNING` rollback regression tests.

## Outcome

Replaced deep-clone `Txn::savepoint` with an incremental undo-log across `rizzdb-index` and `rizzdb-txn`:

- **`TxnIndexes` (`crates/rizzdb-index/src/ordered.rs`):** Added `IndexUndo`, `record_with_undo`,
  `forget_with_undo`, `undo_len`, `clear_undo`, `rollback_to`, and `compact_undo_from` (handling
  multi-row unique-key swaps, first-`old`-entry transitions, and no-op pruning for deleted own-inserts,
  with a fast zero-allocation path for tables without ordered indexes).
- **`Txn` (`crates/rizzdb-txn/src/txn/{mod.rs, write.rs, read.rs}`):** Replaced cloned write-set
  snapshots with $O(1)$ `Txn::savepoint(&mut self)` (validated by `TxnId`, depth, and monotonic
  generation), `Txn::release_savepoint(&mut self, sp)` (freeing undo history immediately when no
  savepoints remain open and compacting the top savepoint tail above `MAX_RECORD`), $O(\Delta)$
  `Txn::rollback_to(&mut self, sp)`, and a `MAX_UNDO_BYTES` (`4 * MAX_RECORD`) ceiling enforced on
  both `insert_write` and `remove_write`.
- **SQL & protocol callers (`crates/rizzdb-query/src/sql/mod.rs`, `crates/rizzdb-server/src/{copy.rs, protocol.rs}`, `crates/rizzdb/src/lib.rs`):**
  Removed the unsafe single-row `INSERT ... RETURNING` savepoint bypass via `with_stmt_savepoint`
  and paired `release_savepoint` across DML statements, `COPY`, embedded `Connection`, and `pgwire`.
- **Verification:** Independent fresh-agent review (`Txn Undo-Log Reviewer`) identified 3 edge cases
  (`remove_write` `MAX_UNDO_BYTES`, no-op `OwnKey`/`IndexUndo` compaction pruning, `TxnId` handle
  validation), all fixed. Added `savepoint_undo_log_nested_indexes_key_refs_and_linear_scaling`
  and `embedded_insert_returning_error_rolls_back_in_open_transaction`; `scripts/check-closeout.py --pre-push`
  (1,493/1,493 tests) and `cargo doc --workspace --no-deps` passed.

