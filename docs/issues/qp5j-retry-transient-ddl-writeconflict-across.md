---
id: ISS-qp5j
title: "Retry transient DDL WriteConflict across autocommit DDL statements in execute_sql"
status: planned
priority: P1
depends: []
created: 2026-12-23
---

# ISS-qp5j — Retry transient DDL WriteConflict across autocommit DDL statements in execute_sql

## Goal

Eliminate CPU-speed-sensitive `WriteConflict` failures on autocommit DDL statements in `crates/rizzdb-query/src/sql/ddl.rs` (e.g. `CREATE TABLE`, `DROP TABLE`, `CREATE VIEW`, `DROP VIEW`, `CREATE SCHEMA`, `DROP SCHEMA`, `CREATE SEQUENCE`, `ALTER SEQUENCE`, `DROP SEQUENCE`, `CREATE INDEX`). Currently only `DropIndex`, `AlterTable`, `Truncate`, and `run_autocommit_ddl` retry transient `WriteConflict` when a concurrent background index build (`IndexReady`) or derived-index publish advances the catalog version, leaving `CREATE TABLE` and `DROP TABLE` exposed to spurious conflicts (observed in `sql::json_facets::json_path_operators_typed_extractors_cast_and_expr_group_by`). Route every autocommit DDL path through bounded transient conflict retry while preserving strict non-retry inside explicit user transactions.
