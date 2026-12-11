---
id: ISS-r6mz
title: "INSERT ON CONFLICT (UPSERT) and DML RETURNING clauses"
status: done
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
closed: 2026-12-11
---

# ISS-r6mz — INSERT ON CONFLICT (UPSERT) and DML RETURNING clauses

## Goal

Idempotent upserts (`INSERT ... ON CONFLICT (...) DO NOTHING | DO UPDATE SET ...`) and
`RETURNING` clauses on `INSERT`, `UPDATE`, and `DELETE` are standard idioms in PostgreSQL backends
and ORMs (Prisma, Drizzle, SQLAlchemy, Diesel). Support both in `rizzdb-sql`, `rizzdb-query`, and
`rizzdb-server` over pgwire Extended Query.

## Behavior

- **SQL grammar & AST (`rizzdb-sql`):**
  - Add `OnConflictClause { target_columns: Option<Vec<String>>, action: ConflictAction }` and `ConflictAction::{DoNothing, DoUpdate { assignments, filter }}` to `Statement::Insert`.
  - Add `returning: Option<Vec<SelectItem>>` to `Statement::Insert`, `Statement::Update`, and `Statement::Delete`.
  - Support column-level and table-level `[CONSTRAINT name] UNIQUE` in `CREATE TABLE` (materialized as a catalog `UNIQUE` ordered index) so `ON CONFLICT (col)` works directly on inline `UNIQUE` columns as well as `CREATE UNIQUE INDEX`.
  - Add `"RETURNING"` to `is_clause_keyword` so `INSERT INTO ... SELECT ... FROM src RETURNING *` never misparses `RETURNING` as a table alias, and update `parse_update_expr` decimal-literal lookahead to stop before `RETURNING`.
  - Update `describe::describe_stmt` and add `describe::describe_returning_items` so `PreparedSql::describe` returns `Some(columns)` with exact output names and types for `INSERT`/`UPDATE`/`DELETE ... RETURNING ...` (and `None` when omitted), and infers parameter types across `ON CONFLICT DO UPDATE SET ... [WHERE ...]` (with both target table and `EXCLUDED` in scope) and `RETURNING` expressions.
- **Unique-index conflict probing (`rizzdb-txn`):**
  - Add `Txn::row_id_by_unique_index(&self, t, index_id, row) -> Result<Option<RowId>>` probing own uncommitted writes first, then committed snapshot entries (falling back to a live-row scan if the index is mid-backfill), returning `Ok(None)` when any indexed column is `NULL` (SQL `NULL`s never conflict).
- **Execution (`rizzdb-query`, `rizzdb-server`):**
  - `ON CONFLICT DO NOTHING`: with no target columns, checks primary key and all unique ordered indexes on the table; with target columns `(c1, ...)`, resolves the matching primary key or unique ordered index (erroring with PostgreSQL SQLSTATE `42P10` if none matches). Conflicting rows are skipped (not counted in affected rows, not emitted to `RETURNING`).
  - `ON CONFLICT (c1, ...) DO UPDATE SET col = expr, ... [WHERE cond]`: requires target columns matching PK or a unique ordered index; evaluates `WHERE` and `SET` expressions with target columns referencing the existing conflicting row and `EXCLUDED.<col>` referencing the proposed incoming row (`DEFAULT` evaluates the column default). When `WHERE` evaluates to false/`NULL`, the row is left unchanged and omitted from `RETURNING`; otherwise `CHECK` constraints are validated on the updated row and `txn.update` updates it in place (counted in affected rows and emitted to `RETURNING`).
  - Wrap `INSERT` with `ON CONFLICT` in a `TxnSavepoint` for statement-level atomicity on errors.
  - `RETURNING <items>` on `INSERT` (emits inserted/upserted rows), `UPDATE` (emits post-update rows), and `DELETE` (emits pre-delete rows) returns `SqlResult::Query(ResultSet)` (preserving empty-row schema when 0 rows match), supporting `*`, columns, aliases, and arbitrary scalar expressions (rejecting aggregates/subqueries).
  - Over pgwire Simple and Extended Query (`Parse` + `Describe` + `Bind` + `Execute`), `RETURNING` emits `RowDescription`, `DataRow` frames, and the DML `CommandComplete` tag (`INSERT 0 N`, `UPDATE N`, `DELETE N`).

## Tests

- Parser & describe unit/integration tests covering `ON CONFLICT DO NOTHING` (with and without target), `ON CONFLICT (...) DO UPDATE SET ... [WHERE ...]`, `RETURNING *` / columns / aliases / expressions on `INSERT`/`UPDATE`/`DELETE`, `CREATE TABLE ... UNIQUE`, and `PreparedSql::describe` parameter + column metadata.
- SQL execution tests in `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs` covering PK and unique-index upserts (including composite keys, `NULL` non-conflict, `EXCLUDED.*`, `DO UPDATE WHERE`, `CHECK` enforcement, `INSERT ... SELECT ... ON CONFLICT ... RETURNING`, `UPDATE ... RETURNING` on non-PK and PK-change paths, `DELETE ... RETURNING`, 0-row `RETURNING`, and invalid conflict target errors).
- pgwire Simple & Extended Query tests in `crates/rizzdb-server/tests/suite/pgwire_basic.rs` verifying `Describe` `RowDescription` + `ParameterDescription`, `DataRow` output, `INSERT 0 N` / `UPDATE N` / `DELETE N` command tags, `42P10` on missing unique arbiter, and real `psycopg` v3 round-trip if applicable.

## Outcome

Implemented PostgreSQL-compatible `INSERT ... ON CONFLICT` upserts and DML `RETURNING` clauses end-to-end across `rizzdb-txn`, `rizzdb-sql`, `rizzdb-query`, and `rizzdb-server`:

- **SQL grammar & metadata (`crates/rizzdb-sql`):** Added `OnConflictClause` / `ConflictAction::{DoNothing, DoUpdate}` on `Statement::Insert`, `returning: Option<Vec<SelectItem>>` on `Insert`/`Update`/`Delete`, inline column-level and table-level `UNIQUE` constraints in `CREATE TABLE` (materialized as catalog unique ordered indexes), `"RETURNING"` in `is_clause_keyword`, and `describe_returning_items` + `ON CONFLICT` `EXCLUDED` parameter inference in `describe::describe_stmt`.
- **Unique-index probing (`crates/rizzdb-txn`):** Added `Txn::row_id_by_unique_index` checking uncommitted writes first, then committed snapshot index entries (with safe live-row scan fallback during index backfill) and SQL `NULL` non-conflict semantics.
- **Execution & pgwire (`crates/rizzdb-query`, `crates/rizzdb-server`):** Implemented `ConflictArbiter::{PrimaryKey, UniqueIndex, Any}` (`42P10` on missing unique arbiter), `DO NOTHING` and `DO UPDATE SET ... [WHERE ...]` with `EXCLUDED.*`, `DEFAULT`, `CHECK` validation, and `TxnSavepoint` atomicity, plus `RETURNING` projection on `INSERT`, `UPDATE`, and `DELETE` returning `SqlResult::Query(ResultSet)` with PostgreSQL `INSERT 0 N` / `UPDATE N` / `DELETE N` tags and full Extended Query `Describe` support.
- **Verification:** `scripts/check-closeout.py --fast` passed all checks (`1406/1406` tests in `nextest --profile ci`).


