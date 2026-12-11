---
id: ISS-fwmy
title: "DML/DDL breadth: INSERT SELECT, VALUES expressions, DEFAULT/CHECK, SAVEPOINT, and embedded transactions"
status: done
priority: P1
milestone: MS-0020
depends: []
split-from: ISS-ts8q
created: 2026-12-11
adrs: [ADR-0056]
closed: 2026-12-11
---

# ISS-fwmy — DML/DDL breadth: INSERT SELECT, VALUES expressions, DEFAULT/CHECK, SAVEPOINT, and embedded transactions

## Goal

Close the core DML, DDL, and transaction-control gaps hit by real PostgreSQL applications and ORMs
(split from `ISS-ts8q`, incorporating SQL `SAVEPOINT` on top of `TxnSavepoint` introduced in
`MS-0021` / `ISS-njcv`):

- `INSERT INTO ... SELECT ...` and arbitrary expressions in `VALUES (...)`;
- Column `DEFAULT` expressions and table/column `CHECK (...)` constraints persisted in the catalog
  and enforced on writes;
- SQL `SAVEPOINT <name>`, `RELEASE [SAVEPOINT] <name>`, and `ROLLBACK [WORK|TRANSACTION] TO
  [SAVEPOINT] <name>` over both embedded SQL and `rizzdb-server` (used by ORMs for nested
  transactions);
- Uniform `BEGIN`, `COMMIT`, and `ROLLBACK` transaction statements across embedded SQL and
  `rizzdb-server`.

## Behavior

- **`INSERT INTO ... SELECT ...` and arbitrary expressions in `VALUES (...)` / `UPDATE SET` (`rizzdb-sql`, `rizzdb-query`):**
  - Extend `Statement::Insert` with `InsertSource::{Values(Vec<Vec<InsertValue>>), Select(Box<SelectStmt>)}` where `InsertValue` is `Default | DecimalText(String) | Expr(SqlExpr)`.
  - Evaluate arbitrary scalar expressions (arithmetic, functions, `CASE`, `CAST`, `||`, `CURRENT_TIMESTAMP`, parameters `$1..$N`, `DEFAULT`) per cell in `VALUES (...)` with statement-scoped UTC clock consistency and exact 18-digit decimal literal preservation for bare decimal tokens.
  - Support `INSERT INTO table [(cols)] [WITH ...] SELECT ...` (including self-insert from the same table: source `SELECT` materializes rows from the transaction's snapshot before inserting, and multi-row inserts are atomic via `TxnSavepoint`).
  - Extend `SqlUpdateExpr` to accept `DEFAULT` and arbitrary scalar `SqlExpr` (including `||`, `ROUND`, `UPPER`, `CASE`, `CAST`, `CURRENT_TIMESTAMP`) in `UPDATE table SET col = expr`.
  - Update `PreparedSql::describe` and parameter counting to infer parameter types across `VALUES` expressions, `INSERT ... SELECT`, and `UPDATE SET` expressions.
- **Catalog-persisted `DEFAULT` expressions and `CHECK (...)` constraints (`rizzdb-core`, `rizzdb-log`, `rizzdb-txn`, `rizzdb-sql`, `rizzdb-query`, `rizzdb-server`):**
  - Add `CheckConstraint { name: Option<String>, expr: String }` and `TableConstraints { default_exprs: BTreeMap<ColumnId, String>, checks: Vec<CheckConstraint> }` to `TableDef` (default-empty; `ColumnDef` and `TableDefInput` stay unchanged).
  - Persist non-empty `TableConstraints` in `CatalogChange::CreateTable` using backward-compatible `CATALOG_KIND_VERSION_3 = 3` in `crates/rizzdb-log/src/codec.rs` (`ADR-0056`); tables without defaults or checks continue writing v1/v2 records byte-identically.
  - Parse column-level `DEFAULT <expr>` and `[CONSTRAINT name] CHECK (<expr>)`, and table-level `[CONSTRAINT name] PRIMARY KEY (...)` and `[CONSTRAINT name] CHECK (<expr>)` in `CREATE TABLE`, capturing exact SQL expression substrings via lexer token spans.
  - Validate `DEFAULT` expressions (no column refs/aggregates/subqueries/params; evaluates & coerces to column type) and `CHECK` expressions (no aggregates/subqueries/params; all column refs resolve to live columns) at `CREATE TABLE` time.
  - Enforce `DEFAULT` on omitted columns and explicit `DEFAULT` in `INSERT`, `UPDATE`, and `COPY FROM STDIN`, and enforce `CHECK` constraints on `INSERT`, `UPDATE`, and `COPY FROM STDIN` (passing on `Bool(true)` or `Null`, failing with `Error::CheckViolation` / PostgreSQL SQLSTATE `23514` on `Bool(false)`).
  - Survive WAL replay, checkpoints, and `Database::open` reopen.
- **SQL `SAVEPOINT` and uniform `BEGIN`/`COMMIT`/`ROLLBACK` (`rizzdb-sql`, `rizzdb-query`, `rizzdb`, `rizzdb-server`):**
  - Parse `BEGIN` / `START TRANSACTION`, `COMMIT` / `END`, `ROLLBACK` / `ABORT`, `SAVEPOINT <name>`, `RELEASE [SAVEPOINT] <name>`, and `ROLLBACK [WORK|TRANSACTION] TO [SAVEPOINT] <name>` into `Statement` in `rizzdb-sql`.
  - Maintain a named savepoint stack (`Vec<(String, TxnSavepoint)>`) on both embedded `rizzdb::Connection` and `rizzdb-server`'s `SessionState`:
    - `SAVEPOINT <name>` requires an active transaction (`25P01` if none); duplicate names push onto the stack and shadow earlier ones.
    - `ROLLBACK TO [SAVEPOINT] <name>` matches the topmost savepoint of that name (`3B001` if missing), destroys inner savepoints, restores uncommitted writes via `Txn::rollback_to`, keeps `<name>` alive for repeated rollbacks, and clears `txn_aborted` in `rizzdb-server` (keeping `state.txn` alive on error while savepoints are active).
    - `RELEASE [SAVEPOINT] <name>` destroys `<name>` and any inner savepoints, keeping their writes in the enclosing scope (`3B001` if missing).
  - Support `BEGIN`/`COMMIT`/`ROLLBACK`/`SAVEPOINT`/`RELEASE`/`ROLLBACK TO` uniformly via `Connection::execute(sql)` in embedded `rizzdb` (and reject transaction-control statements cleanly on stateless `Database::execute`), plus `rizzdb-server` Simple & Extended Query with PostgreSQL command tags (`BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE`).

## Tests

- Codec round-trip tests in `crates/rizzdb-log/src/codec.rs` for `CATALOG_KIND_VERSION_3` (`TableConstraints` defaults & checks) and backward compatibility of v1/v2 records.
- SQL integration tests in `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs` covering `INSERT ... SELECT` (including self-insert, params, atomicity on error), `VALUES` expressions & `DEFAULT`, `UPDATE SET` expressions & `DEFAULT`, `CREATE TABLE` `DEFAULT`/`CHECK` (named/unnamed, column/table-level, NULL passes, false fails with `CheckViolation`, survives checkpoint & reopen), and `PreparedSql::describe`.
- Embedded transaction & savepoint tests in `crates/rizzdb/tests/suite/` covering `Connection::execute` with `BEGIN`, `COMMIT`, `ROLLBACK`, nested `SAVEPOINT`, duplicate savepoint names, repeated `ROLLBACK TO`, `RELEASE`, and error cases (`SAVEPOINT` outside txn, unknown savepoint, stateless `Database::execute("BEGIN")`).
- Server pgwire tests in `crates/rizzdb-server/tests/suite/pgwire_basic.rs` covering `SAVEPOINT` / `ROLLBACK TO` error recovery (clearing aborted `E` state back to `T`), `RELEASE`, `CHECK` violation SQLSTATE `23514`, `COPY` with `DEFAULT`/`CHECK`, and `3B001`/`25P01` errors.

## Outcome

Implemented all DML/DDL breadth and transaction-control capabilities across `rizzdb-core`, `rizzdb-log`, `rizzdb-txn`, `rizzdb-sql`, `rizzdb-query`, `rizzdb`, and `rizzdb-server`, with catalog persistence recorded in `ADR-0056`:

- **Catalog-persisted `DEFAULT` and `CHECK` constraints (`ADR-0056`):** Added `CheckConstraint`, `TableConstraints`, and `TableDef::constraints`, persisted via backward-compatible `CATALOG_KIND_VERSION_3 = 3` in `crates/rizzdb-log/src/codec.rs` (v1/v2 records remain byte-identical for unconstrained tables), with `Engine::create_table_with_options`, `CREATE TABLE` validation, `ALTER TABLE DROP COLUMN` check-dependency rejection, and enforcement across `INSERT`, `UPDATE`, and `COPY FROM STDIN` (`Error::CheckViolation` / SQLSTATE `23514`).
- **DML expression breadth:** Generalized `Statement::Insert` (`InsertSource::{Values, Select}`, `InsertValue::{Default, DecimalText, Expr}`) and `SqlUpdateExpr` (`Default`, `DecimalLiteral`, `Expr(SqlExpr)`), supporting arbitrary scalar expressions, `DEFAULT`, `INSERT ... SELECT` (including snapshot-safe self-insert and `TxnSavepoint` atomicity), statement-scoped UTC clocks, and updated `PreparedSql::describe` parameter inference.
- **SQL `SAVEPOINT` & uniform embedded/server transactions:** Added `Statement::{Begin, Commit, Rollback, Savepoint, ReleaseSavepoint, RollbackToSavepoint}`, `Error::{CheckViolation, InvalidSavepoint, NoActiveTransaction}`, named savepoint stacks on both embedded `rizzdb::Connection` (`savepoint`, `release_savepoint`, `rollback_to_savepoint`, and SQL `Connection::execute`) and `rizzdb-server` (`SAVEPOINT`, `RELEASE [SAVEPOINT]`, `ROLLBACK [WORK|TRANSACTION] TO [SAVEPOINT]` with `E` -> `T` abort recovery and `25P01`/`3B001` SQLSTATEs).
- **Verification:** `scripts/check-closeout.py --fast` passed all checks (`fmt`, `records check`, `xtask check-disallowed`, `clippy`, `doc`, `--no-default-features`, doctests, and `1403/1403` tests in `nextest --profile ci`).


