---
id: ISS-xzwx
title: "COPY FROM STDIN: failed autocommit COPY keeps committed batches and an unterminated row buffers without bound"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
adrs: [ADR-0051]
closed: 2026-12-12
---

# ISS-xzwx — COPY FROM STDIN: failed autocommit COPY keeps committed batches and an unterminated row buffers without bound

## Goal

Findings 4 and 13 (part 2) of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Two confirmed defects in `crates/rizzdb-server/src/copy.rs` plus write-path constraint parity:

- **Atomicity:** an autocommit `COPY b FROM STDIN` of 12,000 good rows followed by a malformed
  row — or aborted by the client with `CopyFail` — returns an error, yet `SELECT count(*) FROM b`
  shows 10,000 rows. The direct path uses `BulkLoadMode::BestEffort`, which falls back to
  `bulk_load_batched` (commit every 5,000 rows) when another session is writing. PostgreSQL leaves
  0 rows.
- **Memory bound:** CopyData without a row terminator is buffered outside `QueryMemoryPool` and
  outside the statement timeout: with `--query-memory-limit-mb 64`, sending 768 MiB of one
  unterminated row grew server RSS from 10 MiB to 787 MiB.
- **Write-path constraint parity (Finding 13):** `Database::insert_rows` and `bulk_load` skip
  `CHECK` and `FOREIGN KEY` checks enforced on SQL paths; unify constraint validation across write
  paths.

When this closes, a failed or aborted `COPY` leaves no rows in any mode, a single COPY row or
buffered tail is capped and charged to the query memory limit, and `CHECK`/`FOREIGN KEY`
constraints are enforced consistently across `COPY`, `insert_rows`, and `bulk_load`. Reproducer:
`docs/reviews/2026-12-12-claude/server_liveness.py copy-partial` / `copy-mem`.

## Behavior

- **Atomic COPY fallback (`crates/rizzdb-txn/src/bulk_load.rs`, `ADR-0051`):**
  - Added `BulkLoadMode::Atomic` and `BulkLoadPath::SingleTxnAtomic`: attempts the direct-run
    atomic manifest install (`DirectAtomic`) and falls back to a **single** WAL-logged MVCC
    transaction (`SingleTxnAtomic`) on ineligibility, active backup hold, or concurrent writer
    races — never non-atomic 5,000-row batches.
  - Updated `handle_copy_from_stdin` (`crates/rizzdb-server/src/copy.rs`) to pass
    `BulkLoadMode::Atomic`.
- **Bounded COPY buffer & cooperative timeout/cancellation (`crates/rizzdb-server/src/copy.rs`,
  `protocol.rs`):**
  - Enforced `MAX_COPY_ROW_BYTES = 16 MiB` and pre-allocation `QueryMemoryPool::reserve` on
    `CopyRecordParser::buf` (plus pool reservation for deferred self-referencing FK rows), returning
    `Error::MemoryBudgetExceeded` (`SQLSTATE 53200`) before extending the buffer, releasing buffers
    immediately on row consumption or error drain.
  - Wired `statement_timeout` and `cancel_flag` into `CopyWireIter` (checked per chunk and bounding
    frame read waits).
- **Write-path `CHECK` / `FOREIGN KEY` parity (`crates/rizzdb/src/lib.rs`):**
  - Enforced compiled table `CHECK` and `FOREIGN KEY` constraints (including deferred
    self-referencing FKs) across `Database::insert_rows_with_durability` and
    `Database::bulk_load_with_mode` (returning `Error::Unsupported` for `BulkLoadMode::DirectOnly`
    on FK-bearing tables).

## Tests

- `crates/rizzdb-txn/tests/fast/bulk_load.rs`:
  `bulk_load_atomic_mode_is_all_or_nothing_on_fallback_and_error` verifying 0 committed rows on
  mid-stream failure after 6,000 rows and `SingleTxnAtomic` fallback under a concurrent writer.
- `crates/rizzdb-server/tests/suite/pgwire_basic.rs`:
  `pgwire_copy_atomicity_bounded_buffer_and_constraint_parity` verifying:
  - `Database::insert_rows` and `Database::bulk_load_with_mode` enforce `CHECK` and `FOREIGN KEY`
    atomically.
  - Autocommit `COPY FROM STDIN` failing after 6,200 rows (bad row or `CopyFail`) under an active
    concurrent writer leaves 0 rows.
  - Unterminated 5+ MiB COPY row under a 4 MiB `QueryMemoryPool` fails cleanly with `53200`,
    keeps the connection synchronized, and leaves 0 rows.

## Outcome

Delivered as specified (amended `ADR-0051`; fresh-agent code review completed; `scripts/check-closeout.py --pre-push` passed with 0 warnings):

- Added `BulkLoadMode::Atomic` / `BulkLoadPath::SingleTxnAtomic` in `crates/rizzdb-txn/src/bulk_load.rs`
  and switched `COPY FROM STDIN` to `BulkLoadMode::Atomic`.
- Bounded `CopyRecordParser::buf` against `QueryMemoryPool` and `MAX_COPY_ROW_BYTES = 16 MiB`
  before allocation and wired `statement_timeout` / `cancel_flag` into `CopyWireIter`.
- Unified `CHECK` and `FOREIGN KEY` enforcement across `Database::insert_rows_with_durability`,
  `Database::bulk_load_with_mode`, and `COPY FROM STDIN`.

