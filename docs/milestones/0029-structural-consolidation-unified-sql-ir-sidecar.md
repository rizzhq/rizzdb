---
id: MS-0029
title: "Structural consolidation: unified SQL IR, sidecar lifecycle, and by-construction bounds"
status: planned
created: 2026-12-13
---

# MS-0029 — Structural consolidation: unified SQL IR, sidecar lifecycle, and by-construction bounds

## Goal

Eliminate the structural root causes behind the highest-churn defect hotspots surfaced during
`MS-0028` (where 4 SQL files accumulated >20.6k LOC and 64 commits across 15 audit rounds, and
sidecar stores, DDL paths, and decode/query bounds repeatedly exhibited mirror-image P0 bugs)
by moving invariants from opt-in discipline to construction-time guarantees — without regressing
serving, FTS, JSON, or OLAP performance and while preparing a clean foundation for `MS-0023`:

1. **Unified SQL Frontend, Typed IR & Physical Fast-Paths** (`ISS-eacx` → `ISS-17np` → `ISS-9b60` → `ISS-gkpt`):
   - Centralize canonical numeric/value semantics, `select_common_type` coercions, and the cast
     registry (including generic recursive `ARRAY` casts) in one module (`ISS-eacx`; inspired by
     `refs/postgres/src/backend/parser/parse_coerce.c` and
     `refs/duckdb/src/function/cast/default_casts.cpp`).
   - Replace five independent type-inference passes (`describe.rs`, `expr_eval.rs`, `binder.rs`)
     with a single `Binder` resolving integer `SlotId` / `ColumnBinding` references and a single
     `TypeCoercion` analyzer pass (`ISS-17np`; inspired by
     `refs/duckdb/src/planner/binder.cpp`, `refs/toydb/src/sql/planner/planner.rs`, and
     `refs/datafusion/datafusion/optimizer/src/analyzer/type_coercion.rs`).
   - Retire AST-level string rewriting (`__corr_N`, derived-table alias rewriting, `JOIN ON`
     lifting in `subquery.rs`) in favor of IR-level decorrelation and split the monolithic
     `expr_eval.rs` / `subquery.rs` / `sql/mod.rs` execution layer (`ISS-9b60`; inspired by
     `refs/datafusion/datafusion/optimizer/src/decorrelate.rs` and
     `refs/duckdb/src/planner/subquery/flatten_dependent_join.cpp`).
   - Convert ad-hoc `SelectStmt` fast-paths (PK point/range/`IN`, FTS BM25, JSON pushdown) into
     physical-plan optimization rules validated by a post-optimization schema/order sanity checker
     (`ISS-gkpt`; inspired by `refs/datafusion/datafusion/physical-optimizer/src/optimizer.rs` and
     `refs/datafusion/datafusion/physical-optimizer/src/sanity_checker.rs`).
2. **By-Construction Resource Bounds & Cooperative Cancellation** (`ISS-7rva`):
   - Replace manual opt-in byte counters in `rizzdb-lsm` decoders with a `BoundedDecodeSink`
     enforcing `MAX_DECOMPRESSED_BYTES` before allocation.
   - Thread an explicit `ExecCtx` (`QueryMemoryPool` + `CancelToken`) with checked container
     proxies (`VecAllocExt`-style) and an `EnsureCooperative` physical-plan pass so every operator
     is bounded and cancellable by construction (inspired by
     `refs/datafusion/datafusion/execution/src/memory_pool/mod.rs` and
     `refs/datafusion/datafusion/physical-optimizer/src/ensure_coop.rs`).
3. **Generic Sidecar Index Lifecycle** (`ISS-k7nq`):
   - Extract a single `SidecarIndexStore<I>` state machine (`Building → Live → Persisting →
     Fallback → Closed`) tested with `loom`/`shuttle` for atomic `apply_commit`, budgeted
     `build_buffer`/`persist_buffer` with rebase, `scan_fallback`, and `CloseState`/checkpoint/DDL
     integration, unifying `FtsStore` and `JsonBitmapStore` (inspired by
     `refs/duckdb/src/storage/table/table_index_list.cpp` and
     `refs/tantivy/src/indexer/segment_updater.rs`; evaluate per-run ClickHouse-style
     `refs/clickhouse/src/Storages/MergeTree/MergeTreeIndices.h` integration as a documented ADR
     alternative).
4. **Unified DDL & Write Commit Fence** (`ISS-8zvs`):
   - Collapse autocommit DDL (`ddl.rs`) into a thin wrapper over transactional DDL (`txn/ddl.rs`,
     `ADR-0060`; inspired by `refs/duckdb/src/catalog/catalog_set.cpp`) and extract a shared
     `CommitFence` / constraint-validation barrier across `Txn::commit`, `bulk_load`, and `COPY`
     (inspired by `refs/postgres/src/backend/commands/copyfrom.c`).
5. **Crate-Naming Hygiene** (`ISS-b4a6`):
   - Rename internal `crates/rizzdb-base` (concurrency/publication primitives sitting above
     `rizzdb-log` and depended on only by `rizzdb-index` and `rizzdb-txn`) to `crates/rizzdb-sync`,
     updating `tools/xtask` lints, living docs, and amending `ADR-0041`.

## Draft Exit Criteria (to finalize with the user before activation)

1. All 8 issues (`ISS-eacx`, `ISS-17np`, `ISS-9b60`, `ISS-gkpt`, `ISS-7rva`, `ISS-k7nq`,
   `ISS-xctj`, `ISS-8zvs`) are `done`, with ADRs documenting the unified SQL IR, `SidecarIndexStore`
   lifecycle, and `CommitFence` contracts.
2. Zero functional regressions across the full test suite, live PG 16 differential & ORM suites
   (`scripts/verify-pg-compat.py`, `scripts/verify-orm-compat.py`), SLT corpora, `loom`/`shuttle`,
   and `nightly.yml`.
3. Zero performance regressions (within measurement noise) on PK point/range serving, FTS BM25 +
   facets, JSON pushdown, and OLAP scan benchmarks compared against pre-`MS-0029` baselines.
4. One 4-domain Red-Team audit round over the refactored subsystems completes with zero
   confirmed P0 defects.

Exit criteria and a protocol are finalized with the user before the milestone becomes active.
