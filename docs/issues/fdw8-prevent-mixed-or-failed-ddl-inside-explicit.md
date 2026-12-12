---
id: ISS-fdw8
title: "Prevent mixed or failed DDL inside explicit BEGIN transactions from silently committing prior DML"
status: done
priority: P1
milestone: MS-0027
depends: [ISS-f3ny, ISS-rqyp]
created: 2026-12-12
adrs: [ADR-0058]
closed: 2026-12-12
---

# ISS-fdw8 — Prevent mixed or failed DDL inside explicit BEGIN transactions from silently committing prior DML

## Goal

In `crates/rizzdb-server/src/protocol.rs`, executing DDL inside an explicit `BEGIN ... COMMIT`
block currently commits any preceding snapshot DML and clears savepoints *before* validating or
executing the DDL statement. As demonstrated in Astra's 2026-12-12 assessment
([2026-12-12-astra.md](../reviews/2026-12-12-astra.md), Section 1):

- `BEGIN; INSERT INTO t VALUES (1); CREATE TABLE t2 (...); ROLLBACK;` leaves row `1` durably
  committed even though the transaction explicitly rolled back.
- Even worse, `BEGIN; INSERT INTO t VALUES (1); CREATE TABLE existing_tbl (...); ROLLBACK;` fails
  with `42P07` **and still leaves row `1` durably committed**!

Eliminate silent implicit commits of uncommitted DML when DDL appears inside an explicit
transaction:
- Either support transactional DDL rollback or reject DDL inside an explicit transaction that
  already has uncommitted DML writes (or active savepoints) *before* committing anything — transitioning
  the transaction cleanly into aborted state (`25P02`, with a clear SQLSTATE such as `25001` /
  `0A000`) so a subsequent `ROLLBACK` (or `COMMIT` on aborted txn) leaves zero prior DML committed.
- Continue supporting clean DDL-only explicit transactions (`BEGIN; CREATE TABLE ...; CREATE INDEX
  ...; COMMIT;` with no preceding uncommitted DML), as required by SQLAlchemy `create_all`,
  Drizzle migrations, and `sqlx` (`scripts/verify-orm-compat.py`).
- Record the contract in `docs/postgresql-compatibility.md` (and an ADR / amendment if altering the
  session transaction contract).

## Behavior

- In `crates/rizzdb-server/src/protocol.rs` (`execute_prepared_sql`), catalog DDL
  (`CREATE`/`DROP`/`ALTER`, excluding transactional `TRUNCATE`) inside an explicit `BEGIN`
  transaction checks whether the active transaction has uncommitted writes (`OwnedTxn::has_writes`)
  or active savepoints (`!state.savepoints.is_empty()`).
  - If either is true, the server rejects the DDL **before** committing or mutating the catalog with
    `Error::InvalidQuery` mapped to `SQLSTATE 25001` (`active_sql_transaction`). The caller's
    `state.mark_error()` transitions the session to aborted state (`25P02`), immediately dropping
    the transaction (rolling back uncommitted DML and releasing the MVCC pin) when no savepoints
    exist, or keeping the transaction alive for `ROLLBACK TO SAVEPOINT` recovery when savepoints
    exist.
  - If neither is true (clean DDL-only or read-only-prefix ORM migration blocks such as
    `BEGIN; CREATE TABLE ...; CREATE INDEX ...; COMMIT;`), the server drops the read-only snapshot
    without calling `commit()`, executes the auto-commit catalog DDL, and reopens a fresh snapshot
    only when the DDL succeeds (on DDL error such as `42P07`, no fresh snapshot is opened and
    `mark_error()` leaves the session in `25P02` with zero MVCC pins held).
- Documented in `ADR-0058` (`2026-12-12, ISS-fdw8`) and `docs/postgresql-compatibility.md`.

## Tests

- Independent-connection committed-row assertions across both `row` and `column` tables for:
  1. `BEGIN; INSERT ...; CREATE TABLE duplicate ...; ROLLBACK;` → `42P07` / error, **0 rows**
     committed after `ROLLBACK` and after server restart.
  2. `BEGIN; INSERT ...; CREATE TABLE fresh ...; ROLLBACK;` → never silently commits the prior
     `INSERT` on `ROLLBACK`.
  3. `BEGIN; CREATE TABLE a ...; CREATE TABLE b ...; COMMIT;` (ORM migration pattern with no prior
     DML) → succeeds cleanly.
- Full `scripts/verify-orm-compat.py` passes with 0 failures.

## Outcome

- Updated `crates/rizzdb-server/src/protocol.rs` (`execute_prepared_sql`) so catalog DDL
  (`CREATE`/`DROP`/`ALTER`, excluding transactional `TRUNCATE`) inside an explicit `BEGIN`
  transaction is rejected with `SQLSTATE 25001` (`active_sql_transaction`) **before** committing or
  mutating anything whenever the active transaction has uncommitted writes (`OwnedTxn::has_writes`)
  or active savepoints (`!state.savepoints.is_empty()`).
- For clean explicit transactions with no prior writes and no active savepoints (ORM migration
  blocks such as `BEGIN; CREATE TABLE ...; CREATE INDEX ...; COMMIT;`), replaced the silent
  `tx.commit()?` with `drop(state.txn.take())` and reopened a fresh snapshot only when DDL succeeds,
  ensuring failing clean DDL (`42P07`) transitions cleanly to `'E'` (`25P02`) with zero leaked MVCC
  pins.
- Amended `ADR-0058` (`2026-12-12, ISS-fdw8`) and updated `docs/postgresql-compatibility.md`.
- Added `explicit_txn_mixed_ddl_never_commits_prior_dml` in
  `crates/rizzdb-server/tests/suite/implicit_txn.rs` covering all 5 catalog DDL variants,
  `INSERT`/`UPDATE`/`DELETE`/`TRUNCATE`/`COPY` preceding writes, Simple/Extended Query,
  implicit-to-explicit `BEGIN` promotion, `DDL → DML → DDL`, savepoint recovery and pin lifecycle,
  clean ORM migrations, independent readers, and disk restart across both `row` and `column`.
- Independent adversarial code review found 0 P0 defects; all P1 test gaps and P2 nits were
  resolved.
- Verified with `scripts/check-closeout.py --fast` + `--pre-push` (1461/1461 passed),
  `scripts/verify-pg-compat.py` vs PostgreSQL 16.16 (361/361 passed),
  `scripts/verify-orm-compat.py` (149/149 passed, 0 failed across all 6 suites), and
  `docs/reviews/2026-12-12-astra/probe.py` (0 committed rows on both `ddl` and `ddl_error` across
  `row` and `column`).

