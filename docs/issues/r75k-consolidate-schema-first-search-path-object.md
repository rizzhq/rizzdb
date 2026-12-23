---
id: ISS-r75k
title: "Consolidate schema-first search_path object resolution across pg_catalog, DML, DDL, and COPY"
status: planned
priority: P2
depends: []
created: 2026-12-23
---

# ISS-r75k — Consolidate schema-first search_path object resolution across pg_catalog, DML, DDL, and COPY

## Goal

Eliminate duplicated `search_path` object-resolution loops across `crates/rizzdb-query/src/sql/pg_catalog.rs`, `crates/rizzdb-query/src/sql/ddl.rs`, and `crates/rizzdb-server/src/copy.rs`. Provide a single shared schema-first resolver (`resolve_catalog_object` / `ResolvedCatalogObject` covering tables, views, and sequences with `$user` expansion and qualified-name handling) exposed on `rizzdb_txn::Txn` (or `rizzdb_query`) so SELECT, DML, DDL, and COPY all share one authoritative implementation and cannot drift on shadowing semantics.
