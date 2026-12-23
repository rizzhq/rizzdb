---
id: ISS-w9m1
title: "Fix transactional DDL snapshot isolation, schema-first search_path, qualified views, and GENERATED ALWAYS rules"
status: planned
priority: P1
milestone: MS-0044
depends: []
created: 2026-12-23
---

# ISS-w9m1 — Fix transactional DDL snapshot isolation, schema-first search_path, qualified views, and GENERATED ALWAYS rules

## Goal

Fix four transactional catalog, view, `search_path`, and identity-column correctness defects,
guided by DuckDB (`refs/duckdb/src/catalog/catalog_set.cpp`), PostgreSQL
(`refs/postgres/src/backend/catalog/namespace.c`, `commands/view.c`, `rewrite/rewriteHandler.c`),
and CockroachDB (`refs/cockroach/pkg/sql/catalog/resolver/resolver.go`, `optbuilder/create_view.go`,
`optbuilder/update.go`):

1. **Transactional DDL snapshot isolation (`ensure_staged_ddl`):** In
   `crates/rizzdb-txn/src/txn/ddl.rs`, truncate `views`, `schemas`, and `sequences` to
   `<= base_version` alongside `tables`, `indexes`, and `lifecycle` so concurrent commits never leak
   into a transaction's staged DDL overlay or cause newly created views/schemas/sequences to vanish.
2. **Canonical schema-qualified `CREATE VIEW`:** In `crates/rizzdb-sql/src/bound.rs` / `ir.rs`,
   qualify unqualified table and view references with their resolved schema name at `CREATE VIEW`
   time so querying the view under a different `search_path` cannot hijack it onto another schema's
   relation.
3. **Schema-first `search_path` resolution:** In `crates/rizzdb-sql/src/ir.rs` and
   `crates/rizzdb-query/src/sql/pg_catalog.rs`, resolve unqualified relation names schema-by-schema
   across both base tables and user views before moving to the next schema (so a view in `s1`
   shadows a table in `s2` under `search_path = s1, s2`, matching PostgreSQL `RelnameGetRelid`).
4. **`GENERATED ALWAYS AS IDENTITY` enforcement:** In `crates/rizzdb-query/src/sql/routed.rs`
   (`enforce_identity_rules`), enforce `OVERRIDING USER VALUE` on `INSERT ... SELECT` (replacing the
   selected column expression with the identity sequence default) and reject non-`DEFAULT`
   assignments to `GENERATED ALWAYS` columns in `INSERT ... ON CONFLICT DO UPDATE` using the same
   validator as `UPDATE`.
5. **Live PostgreSQL 19 & view-invariance tests:** Add tests covering concurrent transactional DDL
   for views/schemas/sequences, view `search_path`-invariance oracle, schema-first shadowing, and
   `GENERATED ALWAYS` `INSERT ... OVERRIDING USER VALUE SELECT` + `ON CONFLICT DO UPDATE`.
