---
id: IS-cvyb
title: "Fix TrackedVec reclaim, savepoint undo_bytes, late TopN/array metering, implicit SET, and COPY P1s"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
closed: 2026-12-26
---

# IS-cvyb — Fix TrackedVec reclaim, savepoint undo_bytes, late TopN/array metering, implicit SET, and COPY P1s

## Goal

Close all 7 P1 findings surfaced by the Round 2 independent blind BARS re-audit across `core`,
`txn-core`, `exec-core`, `server-ops`, and `wire-copy`:

1. **`core` (1 P1):**
   - Invoke `manager.reclaim_for_soft_limit(...)` (and `manager.reclaim()` for `MemoryClass::Cache`)
     and retry on reservation failure in Manager-backed `TrackedVec`/`TrackedBuf`
     (`crates/rizzdb-core/src/memory/alloc.rs`), matching `MemoryManager::try_reserve` and
     `QueryMemoryPool`.
2. **`txn-core` (1 P1):**
   - Preserve exact retained `undo_bytes` for `undo[..strip_from]` in `spill_with_savepoints`
     (`crates/rizzdb-txn/src/txn/mod.rs`) instead of unconditionally resetting `undo_bytes = 0` on
     keyless tables with pinned savepoints.
3. **`exec-core` (2 P1):**
   - Stream/decorate lazily in `try_run_late_top_n`'s FTS fallback (`crates/rizzdb-exec/src/select.rs`)
     instead of eagerly collecting `Vec<Result<Batch>>` unmetered in RAM.
   - Route `PG_ARRAY_INDEX` on `Value::Text` in `crates/rizzdb-exec/src/expr.rs` through metered,
     cancellable `parse_pg_array_metered` (and eliminate the redundant double-parse in `funcs.rs`).
4. **`server-ops` (1 P1):**
   - Call `state.sql.ensure_implicit(...)` before dispatching `ControlCommand::Set`/`Reset` in
     `protocol/simple.rs` and `protocol/extended.rs` so GUC mutations revert if an implicit
     transaction subsequently aborts.
5. **`wire-copy` (2 P1):**
   - Quote literal `\.` in single-column CSV output in `write_copy_csv_field` (`copy.rs`) so
     `COPY TO STDOUT (FORMAT csv)` round-trips cleanly through `COPY FROM STDIN (FORMAT csv)`.
   - Call `tx.enter_statement(statement.shared())` on autocommit `COPY ... FROM STDIN` (`copy.rs`)
     so deferred self-referential FK validation honors cancellation and timeouts.

## References

- `refs/postgres/src/backend/commands/copyto.c`, `refs/postgres/src/backend/utils/misc/guc.c`,
  `refs/datafusion/datafusion/execution/src/memory_pool/pool.rs`.

## Outcome

Closed all 7 P1 findings surfaced by the Round 2 blind BARS re-audit across `core`, `txn-core`,
`exec-core`, `server-ops`, and `wire-copy`:

- **`core`:** Added `BoundedAlloc::try_reclaim_for` outside `Allocator::allocate` and wired
  soft-limit and `MemoryClass::Cache` reclaim-and-retry into `TrackedVec::{try_reserve,
  try_reserve_exact, try_reserve_or_full}` (`crates/rizzdb-core/src/memory/alloc.rs`).
- **`txn-core`:** Fixed both branches of `spill_with_savepoints` (`crates/rizzdb-txn/src/txn/mod.rs`)
  to strip `UndoEntry::Write | UndoEntry::OwnKey` across the full undo log while updating all
  `0..k` savepoint marks and keeping `undo_bytes` exact for keyless tables.
- **`exec-core`:** Replaced eager `Vec<Result<Batch>>` collection in `try_run_late_top_n`'s FTS
  fallback (`crates/rizzdb-exec/src/select.rs`) with a lazy `charged(batches, env.rc).filter_map(...)`
  streaming iterator; extracted `PgArray::subscript_1d` (`crates/rizzdb-core/src/array.rs`) and
  routed `PG_ARRAY_INDEX` on `Value::Text` (`expr.rs`, `funcs.rs`) through single-parse metered
  `eval_array_subscript_text` (`parse_pg_array_metered`).
- **`server-ops`:** Added `implicit_eligible` to `execute_control` (`protocol/{control,simple,extended}.rs`)
  and invoked `state.sql.ensure_implicit(implicit_eligible)?` before `ControlCommand::Set` and
  `ControlCommand::Reset` so GUC mutations revert if an implicit transaction aborts.
- **`wire-copy`:** Quoted literal `\.` in `write_copy_csv_field` (`crates/rizzdb-server/src/copy.rs`)
  for lossless CSV round-trips and bound `tx.enter_statement(statement.shared())` in both autocommit
  `COPY FROM STDIN` branches so deferred FK checks honor cancellation and timeouts.

Verified with 5 new permanent regression tests across `rizzdb-core`, `rizzdb-txn`, `rizzdb-query`,
and `rizzdb-server`, plus full `scripts/check-closeout.py --pre-push` (`16/16` build + `7/7` run
steps, including `pg-regress` 3,862/0 and SQLAlchemy/psycopg compat 433/0).

