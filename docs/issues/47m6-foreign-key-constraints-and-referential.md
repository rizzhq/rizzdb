---
id: ISS-47m6
title: "FOREIGN KEY constraints and referential integrity"
status: done
priority: P1
milestone: MS-0020
depends: []
created: 2026-12-11
adrs: [ADR-0056]
closed: 2026-12-11
---

# ISS-47m6 — FOREIGN KEY constraints and referential integrity

## Goal

Cloud applications and ORMs expect relational referential integrity enforced by the database.
RizzDB currently rejects `REFERENCES` / `FOREIGN KEY` DDL. Add persisted foreign-key definitions
in the catalog, transactional enforcement on `INSERT`/`UPDATE`/`DELETE` under MVCC snapshot
isolation (supporting `RESTRICT`/`NO ACTION`, `CASCADE`, and `SET NULL`), and differential tests
against PostgreSQL/SQLite.

## Behavior

- **Catalog schema & persistence (`rizzdb-core`, `rizzdb-log`, `rizzdb-txn`, `ADR-0056` amendment):**
  - Add `Error::ForeignKeyViolation { table, constraint }` (mapped to PostgreSQL SQLSTATE `23503` in `rizzdb-server`).
  - Add `ForeignKeyAction::{Restrict, Cascade, SetNull}` and `ForeignKeyConstraint { name, columns, parent_table, parent_columns, on_delete, on_update }` to `TableConstraints::foreign_keys` in `rizzdb-core`.
  - Persist `foreign_keys` in `CatalogChange::CreateTable` using backward-compatible `CATALOG_KIND_VERSION_4 = 4` in `crates/rizzdb-log/src/codec.rs` (v1/v2/v3 records remain byte-identical when `foreign_keys` is empty).
  - Resolve self-referencing foreign keys (`TableId(u32::MAX)` sentinel -> assigned `TableId`) inside `Engine::create_table_with_options`, and add `live_tables()` on `Catalog`, `Txn`, and `ReadOnlyTxn`.
- **SQL DDL grammar & validation (`rizzdb-sql`, `rizzdb-query`):**
  - Parse column-level `[CONSTRAINT name] REFERENCES parent [(col)] [ON DELETE action] [ON UPDATE action]` and table-level `[CONSTRAINT name] FOREIGN KEY (cols) REFERENCES parent [(pcols)] [ON DELETE action] [ON UPDATE action]` in `CREATE TABLE`, supporting `RESTRICT`, `NO ACTION`, `CASCADE`, and `SET NULL` in either order.
  - Validate at `CREATE TABLE` time that parent table and columns exist, column counts and data types match, and referenced parent columns match the parent's `PRIMARY KEY` or a `UNIQUE` ordered index (supporting self-referencing FKs).
  - Guard `DROP TABLE`, `TRUNCATE`, and `ALTER TABLE DROP COLUMN` when another live table's foreign key (or the table's own foreign key) depends on the target table/column.
- **Transactional MVCC enforcement (`rizzdb-query`, `rizzdb-server`):**
  - Child writes (`INSERT`, `INSERT ... ON CONFLICT DO UPDATE`, `UPDATE`, `COPY FROM STDIN`): verify every non-NULL FK tuple (`MATCH SIMPLE` — any `NULL` column passes) exists in the parent table under the transaction's MVCC snapshot (including own uncommitted writes and self-referencing multi-row inserts), rejecting violations with `Error::ForeignKeyViolation` (`23503`) and atomic `TxnSavepoint` rollback.
  - Parent `DELETE` and `UPDATE` of referenced parent columns: locate referencing child rows under the same MVCC transaction and apply `RESTRICT`/`NO ACTION` (`Error::ForeignKeyViolation`), `CASCADE` (recursive child delete/update with cycle depth cap = 64), or `SET NULL` (sets child FK columns to `NULL`, enforcing `NOT NULL` and `CHECK` constraints, then recurses).
  - Tables with no incoming/outgoing FKs incur zero extra scans on DML.

## Tests

- Codec round-trip tests in `crates/rizzdb-log/src/codec.rs` for `CATALOG_KIND_VERSION_4` (`foreign_keys` + `default_exprs` + `checks`) and backward compatibility of v1/v2/v3 records.
- SQL integration tests in `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs` covering single-column, composite, and self-referencing FKs, `MATCH SIMPLE` `NULL` handling, `RESTRICT`/`NO ACTION`, `CASCADE`, `SET NULL` (on both `ON DELETE` and `ON UPDATE`, including multi-level cascades and `SET NULL` + `NOT NULL`/`CHECK` interaction), persistence across `checkpoint_flushing` + `Engine::open`, `ON CONFLICT DO UPDATE`, `DROP TABLE`/`TRUNCATE`/`ALTER TABLE DROP COLUMN` guards, and differential parity against SQLite (`PRAGMA foreign_keys = ON`).
- pgwire tests in `crates/rizzdb-server/tests/suite/pgwire_basic.rs` verifying SQLSTATE `23503` on child `INSERT`, parent `DELETE`, `COPY FROM STDIN`, and `CASCADE`/`SET NULL` over pgwire.

## Outcome

- Added `Error::ForeignKeyViolation { table, constraint }` (mapped to PostgreSQL SQLSTATE `23503`), `ForeignKeyAction::{Restrict, Cascade, SetNull}`, and `ForeignKeyConstraint` in `rizzdb-core`, persisted via backward-compatible `CATALOG_KIND_VERSION_4` in `rizzdb-log` (`ADR-0056` amendment), with self-reference sentinel resolution in `rizzdb-txn` and `live_tables()` on `Catalog`/`Txn`.
- Extended `rizzdb-sql` `CREATE TABLE` parsing for column-level `REFERENCES` and table-level `FOREIGN KEY (...) REFERENCES ...` (with `MATCH SIMPLE` and `ON DELETE`/`ON UPDATE` `RESTRICT`/`NO ACTION`/`CASCADE`/`SET NULL`).
- Implemented DDL validation, `DROP TABLE`/`TRUNCATE`/`DROP COLUMN`/`DROP INDEX` dependency guards, and transactional MVCC child/parent enforcement (`INSERT`, `INSERT ... ON CONFLICT DO UPDATE`, `UPDATE`, `DELETE`, `COPY FROM STDIN`, multi-level & self-referencing cascades with depth limit 64) in `crates/rizzdb-query/src/sql/fk.rs` and `crates/rizzdb-server/src/copy.rs`.
- Verified with `scripts/check-closeout.py --fast` (1410/1410 nextest CI tests passing, including `catalog_version_4_foreign_keys_round_trip`, `dml_foreign_keys_enforcement_and_persistence`, `dml_foreign_keys_differential_vs_sqlite` against SQLite `PRAGMA foreign_keys = ON`, and `pgwire_foreign_keys_sqlstate_and_copy`).


