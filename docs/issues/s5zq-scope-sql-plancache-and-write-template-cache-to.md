---
id: ISS-s5zq
title: "Scope SQL PlanCache and write-template cache to Engine/Database instances"
status: planned
priority: P0
milestone: MS-0044
depends: []
created: 2026-12-23
---

# ISS-s5zq — Scope SQL PlanCache and write-template cache to Engine/Database instances

## Goal

`crates/rizzdb-query/src/sql/routed.rs` (`CACHE: OnceLock<PlanCache>`) and
`crates/rizzdb-query/src/sql/write_template.rs` (`SHAPES: OnceLock<Mutex<Vec<Entry>>>`) store
compiled plans in process-global statics keyed only by `(CatalogVersion, sql/shape, param_types)`
without engine/database identity. Two embedded `Database`/`Engine` instances in the same process
(or a dropped and recreated database) both start at `CatalogVersion(1)` and collide on cached
plans/writes, causing wrong-table reads or silent write corruption. In addition, `version_of`
(`routed.rs`) skips the multi-schema cache bypass whenever `Statement::of(&shared)` is `None`.

Guided by DuckDB (`refs/duckdb/src/main/database.cpp`), CockroachDB
(`refs/cockroach/pkg/sql/querycache/query_cache.go`, `opt/cat/catalog.go` `DependencyDigest`), and
RocksDB (`refs/rocksdb/db/table_cache.cc` `db_session_id_`):

1. Eliminate process-global plan and write-template sharing across databases by scoping caches to a
   unique monotonic `EngineId` (or owning caches per `Engine`/`Database` instance) so two databases
   in one process can never collide even at identical `CatalogVersion`s.
2. Fix `version_of` so multi-schema and non-default `search_path` bypasses apply unconditionally
   even when `Statement::of(&shared)` is `None` (or include canonical `(engine_id, search_path,
   catalog_version)` in the key).
3. Add an in-process multi-`Database` isolation oracle testing two simultaneous databases with
   different schemas + drop-and-recreate across `SELECT`, `INSERT`, `UPDATE`, and `DELETE`, plus an
   ADR documenting the engine-scoped plan-cache contract.
