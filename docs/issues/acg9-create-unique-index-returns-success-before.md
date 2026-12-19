---
id: ISS-acg9
title: "CREATE UNIQUE INDEX returns success before validation: duplicates committed, failed index silently dropped"
status: done
priority: P0
milestone: MS-0028
depends: []
created: 2026-12-12
closed: 2026-12-12
adrs: [ADR-0030]
---

# ISS-acg9 — CREATE UNIQUE INDEX returns success before validation: duplicates committed, failed index silently dropped

## Goal

Finding 1 of the [2026-12-12-claude review](../reviews/2026-12-12-claude.md). Over `pgwire`, `CREATE UNIQUE INDEX` on a populated table returns
`CREATE INDEX` as soon as the build is registered (`crates/rizzdb-query/src/sql/mod.rs`,
`Statement::CreateIndex` → `create_ordered_index_with_desc`), while validation runs later in
`crates/rizzdb-txn/src/build.rs`. Two confirmed consequences on row and column storage:

- A duplicate of a pre-existing row inserted within a few milliseconds of the acknowledged DDL
  commits (`INSERT INTO t VALUES (1,1); CREATE UNIQUE INDEX ...; INSERT INTO t VALUES (2,1)` →
  both rows stored).
- When validation finds duplicates (pre-existing or raced in), the index is dropped in the
  background: the client was told success, `pg_indexes` no longer lists the index, and every later
  duplicate is accepted. PostgreSQL returns `23505` from the `CREATE UNIQUE INDEX` statement.

When this closes, a successful SQL `CREATE UNIQUE INDEX` means the index is validated and enforcing
from the next statement on, and a failed validation is reported as `23505` by the statement itself
(embedded `Connection` and `pgwire`). Reproducer: `docs/reviews/2026-12-12-claude/unique_index_backfill.py`
and the `CREATE UNIQUE INDEX` scenario in `iso_constraints.py`.

## Behavior

- SQL `Statement::CreateIndex` for ordered indexes (`CREATE [UNIQUE] INDEX ... [USING ORDERED]`)
  waits synchronously for `Engine::wait_index_ready` before returning `SqlResult::Ddl` (covering
  both `pgwire` and embedded `Connection`).
- Wait loops poll in 50 ms slices and check cooperative query cancellation / `statement_timeout`
  (`crate::budget::check_cancel_now()`) between slices.
- If `wait_index_ready` returns an error (including `Error::UniqueViolation` → `SQLSTATE 23505` on
  pre-existing or concurrently raced duplicates, or `Error::IndexBuildFailed`), or if the statement
  is cancelled/timed out, any non-dropped incomplete index is cleaned up via `engine.drop_index`
  and the error is returned to the caller.
- Once SQL `CREATE [UNIQUE] INDEX` returns `Ok`, the index is durable, `IndexReady`, and
  immediately enforcing uniqueness on the very next statement with zero race window.

## Tests

- `rizzdb-query` (`tests/fast/sql/ordered_index.rs`): across `row` and `column` storage and
  pre-populated tables (1, 3, 500 rows), verify:
  1. `CREATE UNIQUE INDEX` on a populated table immediately rejects duplicate `INSERT` and `UPDATE`
     on the very next statement (0 ms delay, no explicit `wait_index_ready`, both `USING ORDERED`
     and default syntax, with and without restart).
  2. `CREATE UNIQUE INDEX` on a table with existing duplicates returns `Error::UniqueViolation`,
     drops the failed index (allowing retry after fixing duplicates), and leaves no ghost index.
  3. Concurrent writer racing a duplicate during `CREATE UNIQUE INDEX` either fails the writer or
     fails `CREATE UNIQUE INDEX` with `UniqueViolation` — never leaves duplicates with a live
     unique index.
  4. Cancellation during `CREATE INDEX` returns `QueryCancelled` and drops the incomplete index.
- `rizzdb-server` `pgwire` test verifying `CREATE UNIQUE INDEX` with duplicates returns `SQLSTATE
  23505` and immediately enforces uniqueness on the next query.

## Outcome

Delivered as specified (local checks: `scripts/check-closeout.py --pre-push` passed 1,480/1,480 CI
tests with 0 warnings):

- Updated `Statement::CreateIndex` in `crates/rizzdb-query/src/sql/mod.rs` so SQL ordered index
  creation (`CREATE [UNIQUE] INDEX ... [USING ORDERED]`) waits synchronously via
  `Engine::wait_index_ready` in 50 ms cooperative-cancellation slices (`budget::check_cancel_now()`)
  before returning `SqlResult::Ddl`, cleaning up any non-dropped index via `engine.drop_index` on
  validation failure or cancellation.
- Added `create_unique_index_is_synchronous_validates_duplicates_and_enforces_immediately` in
  `crates/rizzdb-query/tests/fast/sql/ordered_index.rs` (row + column storage, manual + background
  workers, 1/3/200 pre-populated rows, immediate 0 ms duplicate rejection, pre-existing duplicate
  failure + retry after dedup, and concurrent duplicate-writer race) and
  `pgwire_create_unique_index_synchronous_enforcement_and_23505` in
  `crates/rizzdb-server/tests/suite/pgwire_basic.rs` verifying `SQLSTATE 23505` and empty
  `pg_indexes` after failure.


