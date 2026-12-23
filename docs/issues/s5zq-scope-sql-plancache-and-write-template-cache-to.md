---
id: ISS-s5zq
title: "Scope SQL PlanCache and write-template cache to Engine/Database instances"
status: done
priority: P0
milestone: MS-0044
depends: []
created: 2026-12-23
adrs: [ADR-0103]
closed: 2026-12-23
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

## Outcome

- **Engine-owned SQL caches (`ADR-0103`):** Added process-unique monotonic `engine_id: u64` and a
  lazy per-engine `sql_caches: OnceLock<Box<dyn Any + Send + Sync>>` slot on `EngineInner`
  (`crates/rizzdb-txn/src/{lib,open,txn/mod}.rs`). Replaced process-global `CACHE` in
  `crates/rizzdb-query/src/sql/routed.rs` and `SHAPES` in
  `crates/rizzdb-query/src/sql/write_template.rs` with per-engine `EngineSqlCaches` (`PlanCache` +
  `WriteShapeCache`), eliminating cross-database collisions, cross-database mutex contention, and
  retained plans after database drop.
- **Prepared-statement memo scoping (`crates/rizzdb-query/src/sql/routed.rs`):** Added `engine_id`
  to `Memoized` and `WriteMemoized` so reusing a `PreparedSql` handle across different `Engine`
  instances never serves a plan compiled for another database.
- **Unconditional multi-schema bypass (`crates/rizzdb-query/src/sql/routed.rs`):** Moved
  `txn.live_schemas().len() > 1` ahead of `Statement::of(&shared)` in `version_of` so direct `Txn`
  callers without an attached `Statement` also bypass the cache whenever multiple schemas exist.
- **ADR & verification:** Recorded `ADR-0103` (`docs/adr/0103-engine-scoped-sql-plan-and-write-template-caches.md`),
  added `multi_engine_plan_cache_and_write_template_isolation_oracle` in
  `crates/rizzdb-query/tests/fast/sql/ddl_dml.rs` covering simultaneous engines at identical
  `CatalogVersion`s with swapped `TableId`s/schemas, cross-engine `PreparedSql` reuse, drop-and-recreate
  reuse, and direct multi-schema `Txn` queries. Fixing cross-engine plan leaks also exposed that
  `pk_pushdown::filtered_pk_equality_prefix_and_deep_limit_order_pushdown` had previously reused
  the `column` engine's cached `BitmapScan` plan on the `row` engine; updated the sparse-index
  assertion to accept either `BitmapScan` or covering `OrderedIndex range=[99, 99]`. Verified with
  full `scripts/check-closeout.py --pre-push` (all 18/18 steps passed).

