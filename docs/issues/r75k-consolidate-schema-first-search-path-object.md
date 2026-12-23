---
id: ISS-r75k
title: "Consolidate schema-first search_path object resolution across pg_catalog, DML, DDL, and COPY"
status: done
priority: P2
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-r75k — Consolidate schema-first search_path object resolution across pg_catalog, DML, DDL, and COPY

## Goal

Eliminate duplicated `search_path` object-resolution loops across `crates/rizzdb-query/src/sql/pg_catalog.rs`, `crates/rizzdb-query/src/sql/ddl.rs`, and `crates/rizzdb-server/src/copy.rs`. Provide a single shared schema-first resolver (`resolve_catalog_object` / `ResolvedCatalogObject` covering tables, views, and sequences with `$user` expansion and qualified-name handling) exposed on `rizzdb_txn::Txn` (or `rizzdb_query`) so SELECT, DML, DDL, and COPY all share one authoritative implementation and cannot drift on shadowing semantics.

## Outcome

- Added `ResolvedCatalogObject` (`Table`, `View`, `Sequence`) and `Txn::resolve_catalog_object` / `Txn::resolve_catalog_object_in_schema` in `crates/rizzdb-txn/src/txn/mod.rs` (re-exported from `crates/rizzdb-txn/src/lib.rs`) as the single schema-first resolver across tables, views, and sequences with `$user` expansion and qualified-name parsing.
- Deleted the duplicated lookup loops in `crates/rizzdb-query/src/sql/ddl.rs` (`ResolvedObject`, `resolve_object_in_schema`, `resolve_object`), `crates/rizzdb-server/src/copy.rs` (`CopyRelation`, `resolve_copy_relation_in_schema`, `resolve_copy_relation`), and `crates/rizzdb-query/src/sql/pg_catalog.rs` (`CatalogReader::table_id` now delegates directly to `resolve_relation`, which delegates per-schema lookups to `Txn::resolve_catalog_object_in_schema`).
- Extended `sql::ddl_dml::single_user_schema_search_path_cache_isolation_and_dml_ddl_shadowing` to also verify that a sequence in an earlier schema shadows a base table in a later schema across `SELECT`, `INSERT`, and `DROP TABLE`.
