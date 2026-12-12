---
id: ISS-fdw8
title: "Prevent mixed or failed DDL inside explicit BEGIN transactions from silently committing prior DML"
status: planned
priority: P1
milestone: MS-0027
depends: [ISS-f3ny, ISS-rqyp]
created: 2026-12-12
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

## Tests

- Independent-connection committed-row assertions across both `row` and `column` tables for:
  1. `BEGIN; INSERT ...; CREATE TABLE duplicate ...; ROLLBACK;` → `42P07` / error, **0 rows**
     committed after `ROLLBACK` and after server restart.
  2. `BEGIN; INSERT ...; CREATE TABLE fresh ...; ROLLBACK;` → never silently commits the prior
     `INSERT` on `ROLLBACK`.
  3. `BEGIN; CREATE TABLE a ...; CREATE TABLE b ...; COMMIT;` (ORM migration pattern with no prior
     DML) → succeeds cleanly.
- Full `scripts/verify-orm-compat.py` passes with 0 failures.
