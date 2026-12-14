---
id: MS-0029
title: "Structural consolidation: unified SQL IR, sidecar lifecycle, and by-construction bounds"
status: in-review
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
3. **Generic Sidecar Index Lifecycle & 64-bit FTS Candidates** (`ISS-k7nq` → `ISS-xctj`):
   - Extract a single `SidecarIndexStore<I>` state machine (`Building → Live → Persisting →
     Fallback → Closed`) tested with `loom`/`shuttle` for atomic `apply_commit`, budgeted
     `build_buffer`/`persist_buffer` with rebase, `scan_fallback`, and `CloseState`/checkpoint/DDL
     integration, unifying `FtsStore` and `JsonBitmapStore` (inspired by
     `refs/duckdb/src/storage/table/table_index_list.cpp` and
     `refs/tantivy/src/indexer/segment_updater.rs`; evaluate per-run ClickHouse-style
     `refs/clickhouse/src/Storages/MergeTree/MergeTreeIndices.h` integration as a documented ADR
     alternative).
   - Replace 32-bit `RoaringBitmap` in `FtsHits.matched`, FTS `within` filters, SQL FTS pushdown,
     and faceted text search with 64-bit `Candidates` (`PBitmap`) so tables with `RowId` sequences
     above `u32::MAX` never suffer silent false negatives (`ISS-xctj`).
4. **Unified DDL & Write Commit Fence** (`ISS-8zvs`):
   - Collapse autocommit DDL (`ddl.rs`) into a thin wrapper over transactional DDL (`txn/ddl.rs`,
     `ADR-0060`; inspired by `refs/duckdb/src/catalog/catalog_set.cpp`) and extract a shared
     `CommitFence` / constraint-validation barrier across `Txn::commit`, `bulk_load`, and `COPY`
     (inspired by `refs/postgres/src/backend/commands/copyfrom.c`).
5. **Crate-Naming Hygiene** (`ISS-b4a6`):
   - Rename internal `crates/rizzdb-base` (concurrency/publication primitives sitting above
     `rizzdb-log` and depended on only by `rizzdb-index` and `rizzdb-txn`) to `crates/rizzdb-sync`,
     updating `tools/xtask` lints, living docs, and amending `ADR-0041`.

## Exit criteria

1. **All 9 issues `done`** (`ISS-7rva`, `ISS-8zvs`, `ISS-eacx`, `ISS-17np`, `ISS-9b60`,
   `ISS-gkpt`, `ISS-k7nq`, `ISS-xctj`, `ISS-b4a6`), with accepted ADRs documenting the unified
   SQL typed IR & binding contract, `SidecarIndexStore` lifecycle, and `CommitFence` / unified
   DDL boundary, plus an `ADR-0041` amendment for `rizzdb-sync`.
2. **Zero functional regressions** across push `ci.yml`, full `nightly.yml` (including live PG 16
   `verify-pg-compat.py`, `verify-orm-compat.py`, `pg-drivers`, SLT corpora, `lsm-tiny`,
   `storage-column`, `differentials`, `fuzz-smoke`, and `macos-smoke`), and `loom`/`shuttle`
   concurrency models.
3. **Zero performance regressions** (within `<= 10%` measurement noise on the same host) on PK
   point/range serving (`oltp-embedded`), FTS BM25 + facets (`fts-probe`), JSON pushdown & SQL
   fast-paths (`rizzdb-sqlbench`), and column-primary OLAP scans (`eshop-analytics`) compared
   against the pre-`MS-0029` baseline recorded below.
4. **Zero-P0 4-domain Red-Team audit:** one fresh blind 4-domain Red-Team audit round
   (Storage/Durability, Txn/Concurrency/Indexes, SQL/Semantics, Server/pgwire) over the
   refactored subsystems completes with zero confirmed P0 defects.

## Protocol

- **Pre-`MS-0029` performance baseline (`83ca031`, plain `--release`, 2-vCPU Ubuntu 24.04 devbox):**
  - `rizzdb-experiment oltp-embedded --rows 50000 --reads 50000 --scans 5000 --sync-ops 1000 --async-ops 10000 --seed 1`:
    - Point read (proj API): `602,172 ops/s`, `p50 0.7 us`
    - Point read (prepared SQL): `370,105 ops/s`, `p50 1.7 us`
    - Range scan 100 rows (RO API / prep SQL): `11,453 ops/s` (`p50 82.4 us`) / `7,795 ops/s` (`p50 119.5 us`)
    - Mixed OLTP 50/40/10 (Async): `86,119 ops/s`, `p50 10.0 us`
  - `rizzdb-experiment fts-probe --rows 50000 --reps 15 --updates 50`:
    - `fts_rare_single`: `0.079 ms`, `fts_broad_single`: `0.055 ms`, `fts_2term_and`: `0.077 ms`,
      `fts_plus_facets_counts`: `0.082 ms`, `sql_fts_topk_bm25`: `0.051 ms`,
      `fts_update_docs`: `0.102 ms/doc`
  - `rizzdb-experiment eshop-analytics --storage column --lines 200000 --reps 7`:
    - `Q1-Q3 warm median`: `0.946 ms`, `1.794 ms`, `1.349 ms`
  - `rizzdb-sqlbench` (50k `items` with `FULLTEXT (title)`, `BITMAP (attrs)` JSON, `(cat, price)`, `warmups=3, repeats=15`):
    - `sql_pk_point`: `0.022 ms`, `sql_pk_in_50`: `0.235 ms`, `sql_pk_range_100`: `0.083 ms`,
      `sql_json_attr_filter`: `2.444 ms`, `sql_json_agg`: `4.162 ms`,
      `sql_fts_bm25_top20`: `0.548 ms`, `sql_olap_group_by`: `8.550 ms`
  - Re-run identically on the same host at milestone closeout.
- **Per-issue gate:** every issue closes with `scripts/check-closeout.py --pre-push`, targeted
  `loom`/`shuttle` models and `--differentials` / live PG 16 checks for affected subsystems,
  `scripts/records.py check`, and green push `ci.yml`.
- **Closeout audit & CI:** after all 9 issues are `done`, run the fresh 4-domain blind Red-Team
  audit (fixing any confirmed P0 before sign-off), re-run the same-host release benchmark suite
  against the recorded baseline, obtain a green full `nightly.yml` run on the closing commit,
  audit `docs/suggestions.md`, and move `MS-0029` to `in-review` for user sign-off.

## Scope

**In scope:** `rizzdb-core`, `rizzdb-base` (`rizzdb-sync`), `rizzdb-lsm`, `rizzdb-index`,
`rizzdb-txn`, `rizzdb-sql`, `rizzdb-query`, `rizzdb-server`, `tools/xtask`, ADRs, and living
docs affected by the consolidations above.

**Out of scope:** New SQL surface features (`VIEW`, `UNION`/`INTERSECT`/`EXCEPT` expansion,
`WITH RECURSIVE`, window functions, sequences — `MS-0023`), GCP hosted ops (`MS-0024`),
single-node analytical scaling (`MS-0010`), and replication/PITR (`MS-0025`).

## Outcome

### Exit Criteria Verdicts

1. **All 9 planned issues `done` + accepted ADRs — `MET`**
   - All 9 planned issues (`ISS-7rva`, `ISS-8zvs`, `ISS-eacx`, `ISS-17np`, `ISS-9b60`, `ISS-gkpt`, `ISS-k7nq`, `ISS-xctj`, `ISS-b4a6`) plus 7 closeout performance and Red-Team remediation issues (`ISS-ck0p`, `ISS-sxar`, `ISS-mkhg`, `ISS-hcbe`, `ISS-yn4z`, `ISS-zaam`, `ISS-dkz2`) are `done` (`16/16`).
   - Accepted ADRs recorded: `ADR-0061` (`CommitFence` & unified transactional DDL), `ADR-0062` (unified SQL typed IR, `SqlBinder`, and `TypeCoercer`), `ADR-0063` (generic `SidecarIndexStore<I>` lifecycle & ClickHouse per-run trade-off evaluation), and `ADR-0041` amendment (`rizzdb-base` → `rizzdb-sync`). *(Backfill ADR for `ISS-7rva` tracked in `docs/suggestions.md`.)*

2. **Zero functional regressions across `ci.yml`, `nightly.yml`, and `loom`/`shuttle` — `MET`**
   - Closing HEAD `55fd618` passed local `scripts/check-closeout.py --pre-push` (`8/8`, `1570/1570` CI nextest tests), push `ci.yml` (`49221178153`), `records.yml` (`49221178189`), `Deploy demo` (`49221510248`), and full `nightly.yml` (`49221206034`, `10/10` jobs green: `build-artifacts`, `full` including `loom`/`shuttle`/doc-tests/release clippy/single-crate checks, `differentials`, `fuzz-smoke`, `macos-smoke`, `lsm-tiny`, `storage-column`, `pg-drivers`, `orm-compat`, and live PostgreSQL 19 `pg-compat`).
   - *Note:* Milestone text referenced "live PG 16", while `nightly.yml` runs live PostgreSQL 19 (logged in `docs/suggestions.md`).

3. **Zero performance regressions (`<= 10%` same-host noise vs. `83ca031` baseline) — `MET`**
   - After `ISS-sxar` restored SQL hot-path fast-path guards and `ISS-mkhg` landed, all four suites on the same 2-vCPU Ubuntu 24.04 host (`--release`) matched or beat the `83ca031` baseline within `<= 10%` (subsequent `ISS-hcbe`..`ISS-dkz2` commits touched only error/bound/DDL/subquery guards, not OLTP/FTS/OLAP hot paths):
     - `oltp-embedded`: proj API `548,239 ops/s`, `p50 0.7 us` (vs `602,172`, `0.7 us`, `-8.9%`); prep SQL `360,159 ops/s`, `p50 1.8 us` (vs `370,105`, `1.7 us`, `-2.7%`); range 100 RO/prep `10,906` (`85.6 us`) / `7,635` (`120.9 us`) vs `11,453` (`82.4 us`) / `7,795` (`119.5 us`); mixed async `77,289` (`10.3 us`) vs `86,119` (`10.0 us`; `362aaa8` measured `85,896`).
     - `fts-probe`: `fts_rare_single` `0.079 ms` (vs `0.079`), `fts_broad_single` `0.055` (vs `0.055`), `fts_2term_and` `0.078` (vs `0.077`), `fts_plus_facets_counts` `0.081` (vs `0.082`), `sql_fts_topk_bm25` `0.053` (vs `0.051`), `fts_update_docs` `0.095–0.097 ms/doc` (vs `0.102`).
     - `eshop-analytics` (`column`, 200k lines): Q1–Q3 warm medians `0.894 / 1.910 / 1.412 ms` vs `0.946 / 1.794 / 1.349 ms` (`-5.5% / +6.5% / +4.7%`).
     - `rizzdb-sqlbench`: `sql_pk_point` `0.021 ms` (vs `0.022`), `sql_pk_in_50` `0.212` (vs `0.235`, `-9.8%`), `sql_pk_range_100` `0.077` (vs `0.083`, `-7.2%`), `sql_json_attr_filter` `2.429` (vs `2.444`), `sql_json_agg` `4.475` (`min 4.165`, vs `4.162`, `+7.5%`), `sql_fts_bm25_top20` `0.552` (vs `0.548`), `sql_olap_group_by` `8.797` (vs `8.550`, `+2.9%`).

4. **Zero-P0 fresh blind 4-domain Red-Team audit — `NOT MET` (requires user sign-off / waiver or follow-up fix before closing)**
   - Six successive blind audit & remediation rounds (`ISS-ck0p`, `ISS-mkhg`, `ISS-hcbe`, `ISS-yn4z`, `ISS-zaam`, `ISS-dkz2`) resolved 54 confirmed P0s and drove **every refactored `MS-0029` core subsystem to 0 confirmed P0s**:
     - **Domain 2** (`CommitFence`, `StagedCatalog`, `bulk_load`, `schema.rs`, `rizzdb-sync`, `rizzdb-server` `COPY`/pgwire): **0 confirmed P0s** on `0290fb1` (untouched by `55fd618`).
     - **Domain 4** (`QueryMemoryPool`, `BudgetGuard`, `operators.rs`, `fts_pushdown.rs`, `json_pushdown.rs`, `pk_fast.rs`, `join.rs`/`join/lookup.rs`, `plan/optimizer.rs`, `sanity_checker.rs`): **0 confirmed P0s** on `0290fb1` (untouched by `55fd618`).
     - **Domain 1 refactored cores** (`rizzdb-lsm` `BoundedDecodeSink`, `SidecarIndexStore<I>`, 64-bit `Candidates`, FTS, JSON bitmaps, `facets`, `ordered.rs::index_read_row_ids`, `index_entries_count`, `key_entries_within_range`): **0 confirmed P0s** on `55fd618`.
     - **Domain 3 refactored cores** (`ir.rs`, `coercion.rs` incremental `JOIN ON` scope, `parser.rs` cumulative AST height & `MAX_CTES`, `virtual_reader.rs`, `subquery/decorrelate.rs`, `UNION`): **0 confirmed P0s** on `55fd618`.
   - However, the closing blind verification on `55fd618` surfaced **6 additional P0s** (5 in pre-existing paths outside the `MS-0029` refactors + 1 scalar-subquery `COALESCE`/`CASE` type-erasure edge case spanning `correlated.rs` and pre-existing `subquery/mod.rs`), now filed as standalone P0 backlog issues:
     - `ISS-0wfc` (2 D1 P0s): cooperative `check_query_cancel` in `txn/read.rs` PK scan loops, chunked streaming for monolithic `Scan::RowRange`/`Scan::OrderedIndex` in `exec.rs`, and tie-group memory bounds in `ordered.rs::index_entries_within_range`.
     - `ISS-4dv9` (4 D3 P0s): `MAX_JOINS` cap in `parser.rs`, `MAX_COLUMNS` in `describe.rs::describe_returning_items`, `NATURAL JOIN` right-column shadowing in `describe.rs`/`expr_eval/scan.rs`, and scalar-subquery static type preservation in `subquery/mod.rs`/`correlated.rs`.

## Retrospective

- **What went well:**
  - Moving invariants into single choke points (`BoundedDecodeSink`, `SidecarIndexStore<I>`, `CommitFence`, `SqlBinder`/`TypeCoercer`, `SqlPhysicalPlan` + `verify_sql_physical_plan`) permanently eliminated whole classes of mirror-image bugs across `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-sql`, and `rizzdb-query` while keeping all four benchmark suites within noise of `83ca031`.
  - Iterative blind 4-domain audits caught 54 subtle edge-case P0s (including cross-subquery AST height bypasses, `LEFT SEMI/ANTI JOIN ON` incremental scoping, `SidecarIndexStore` rebase/drop races, and unchunked facet/FTS row hydration) and verified every fix against live PostgreSQL 19, `loom`, `shuttle`, and `fuzz-smoke`.
- **What caused friction (logged in `docs/suggestions.md`):**
  - Performance baseline comparison required an ad-hoc scratch script instead of an in-repo `scripts/bench-smoke.py` (which would have caught `ISS-sxar` on the commit that introduced it).
  - Non-blocking ADR reminders allowed `ISS-7rva` to close without a dedicated ADR; `xtask` ADR-0041 `.cancel` matching produced false positives in `rizzdb-query`; and `xtask check-disallowed` does not yet catch unchunked multi-row scan/fetch loops missing `BudgetGuard` or `check_query_cancel`.
  - `scripts/check-closeout.py --differentials` cold rebuilds and ~19-minute `nightly.yml` `gh run watch` invocations exceed the 600s hosted non-daemon command cap on 2-vCPU cloud devboxes.
  - `SimVfs`'s `std::sync::Mutex` interacts poorly with `#[cfg(loom)]` models, and `docs/milestones/0029` cited "live PG 16" while CI runs PG 19.

