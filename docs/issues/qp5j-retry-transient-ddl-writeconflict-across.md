---
id: ISS-qp5j
title: "Retry transient DDL WriteConflict across autocommit DDL statements in execute_sql"
status: done
priority: P1
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-qp5j — Retry transient DDL WriteConflict across autocommit DDL statements in execute_sql

## Goal

Eliminate CPU-speed-sensitive `WriteConflict` failures on autocommit DDL statements in `crates/rizzdb-query/src/sql/ddl.rs` (e.g. `CREATE TABLE`, `DROP TABLE`, `CREATE VIEW`, `DROP VIEW`, `CREATE SCHEMA`, `DROP SCHEMA`, `CREATE SEQUENCE`, `ALTER SEQUENCE`, `DROP SEQUENCE`, `CREATE INDEX`). Currently only `DropIndex`, `AlterTable`, `Truncate`, and `run_autocommit_ddl` retry transient `WriteConflict` when a concurrent background index build (`IndexReady`) or derived-index publish advances the catalog version, leaving `CREATE TABLE` and `DROP TABLE` exposed to spurious conflicts (observed in `sql::json_facets::json_path_operators_typed_extractors_cast_and_expr_group_by`). Route every autocommit DDL path through bounded transient conflict retry while preserving strict non-retry inside explicit user transactions.

## Outcome

- Collapsed all 12 autocommit transactional DDL arms (`CreateTable`, `DropTable`, `DropIndex`, `AlterTable`, `Truncate`, `CreateView`, `DropView`, `CreateSchema`, `DropSchema`, `CreateSequence`, `AlterSequence`, `DropSequence`) in `crates/rizzdb-query/src/sql/ddl.rs::exec_stmt_on_engine` into one unified retry loop delegating to `exec_stmt_in_txn`, checking `statement.check_now()?`, yielding on contention, and retrying transient `Error::WriteConflict` (up to 1,024 attempts) and `Error::SnapshotTooOld` (up to `MAX_LOCK_WAIT_RETRIES`).
- Preserved strict non-retry semantics inside explicit `BEGIN ... COMMIT` user transactions.
- Added concurrency regression test `sql::ddl_dml::autocommit_ddl_retries_transient_write_conflicts_under_concurrency` in `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs`.
