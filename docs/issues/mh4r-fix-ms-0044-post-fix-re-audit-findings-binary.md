---
id: ISS-mh4r
title: "Fix MS-0044 post-fix re-audit findings (binary array recursion/OID, single-schema PlanCache, DML/DDL search_path, spill error propagation)"
status: done
priority: P0
milestone: MS-0044
depends: []
created: 2026-12-23
closed: 2026-12-23
---

# ISS-mh4r — Fix MS-0044 post-fix re-audit findings (binary array recursion/OID, single-schema PlanCache, DML/DDL search_path, spill error propagation)

## Goal

Remediate all 4 P0/P1 findings surfaced by the focused post-fix blind re-audit across the 6 `MS-0044` defect classes:

1. **[P0 — Binary array decoder recursion DoS + element OID mismatch]:** `decode_pg_binary_array` (`crates/rizzdb-core/src/array.rs`) called `DataType::decode_pg_binary_oid(wire_elem_oid, slice)` without rejecting array OIDs (allowing unbounded mutual recursion `decode_pg_binary_array <-> decode_pg_binary_oid` -> stack overflow crash on a crafted Extended Query `Bind`) and without checking `wire_elem_oid` compatibility against `expected_elem` (allowing e.g. `TEXT` wire OID 25 inside a declared `INT4[]` parameter).
2. **[P1 — Off-by-one `txn.live_schemas().len() > 1` in `routed.rs::version_of`]:** `Catalog::live_schemas()` excludes implicit `"public"`, so creating 1 user schema (`rizzdb` matching `$user`) left `live_schemas().len() == 1`, bypassing the guard and allowing `PlanCache`/`WriteShapeCache`/`Memo`/`WriteMemo` hits across `["$user", "public"]` and `["public"]`.
3. **[P1 — Schema-first `search_path` bypassed in DML and DDL]:** `bind_insert` / `bind_target` (`crates/rizzdb-sql/src/bound.rs`) called `catalog.table_id` instead of `catalog.resolve_relation`, and `ddl.rs::{resolve_table, resolve_view_key, resolve_sequence_key}` searched object kinds separately across `search_path` instead of schema-first across the shared namespace, letting `INSERT`/`UPDATE`/`DELETE`/`DROP TABLE`/`TRUNCATE`/`ALTER TABLE`/`DROP VIEW` silently target an object in a later schema shadowed by a different object kind in an earlier schema.
4. **[P1 — Swallowed spill read I/O errors in `WriteOverlay::spilled_has_active` and `Txn::remove_own_key`]:** `insert_write` and `remove_write` called unchecked `spilled_has_active` (swallowing spill read `Error::Io` as `false` and risking silent resurrection of spilled inserts), and `remove_own_key` panicked via `.ok().flatten().expect(...)` or dropped tombstones on spill I/O errors.

## Outcome

- Added `DataType::resolve_pg_binary_array_elem` (`crates/rizzdb-core/src/types.rs`) and enforced it in `decode_pg_binary_array` (`crates/rizzdb-core/src/array.rs`), rejecting unsupported OIDs, nested array OIDs (eliminating mutual recursion), and element OIDs incompatible with `expected_elem`.
- Changed `txn.live_schemas().len() > 1` to `!txn.live_schemas().is_empty()` in `crates/rizzdb-query/src/sql/routed.rs::version_of`.
- Added `resolve_writable_table_id` backed by `catalog.resolve_relation` in `crates/rizzdb-sql/src/bound.rs` (`bind_insert`, `bind_target`), and unified `crates/rizzdb-query/src/sql/ddl.rs` object lookup behind schema-first `resolve_object` across tables, views, and sequences.
- Deleted unchecked `WriteOverlay::spilled_has_active` (`crates/rizzdb-txn/src/txn/overlay.rs`), switched `insert_write` and `remove_write` to `spilled_has_active_checked()?`, and made `Txn::remove_own_key -> Result<()>` propagate all spill read errors before mutating `undo` or `own_keys` (`crates/rizzdb-txn/src/txn/{write,ddl}.rs`).
- Added regression tests covering all 4 fixes: `array::tests::decode_pg_binary_array_rejects_nested_array_oid_and_element_oid_mismatch`, live TCP Extended Query checks in `pgwire_extended::pgwire_hostile_binary_array_utf8_numeric_float_and_ddl_desync`, `ddl_dml::single_user_schema_search_path_cache_isolation_and_dml_ddl_shadowing`, live PG 19 cases in `tests/pg_regress/schemas.sql`, and `chunked_txn::spilled_write_and_own_key_read_faults_propagate_without_resurrection_or_panic`.
