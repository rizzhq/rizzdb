---
id: IS-cvyb
title: "Fix TrackedVec reclaim, savepoint undo_bytes, late TopN/array metering, implicit SET, and COPY P1s"
status: planned
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-26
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
