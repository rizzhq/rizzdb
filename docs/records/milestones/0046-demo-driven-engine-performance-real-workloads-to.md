---
id: MS-0046
title: "Demo-driven engine performance: real workloads to synthetic benchmarks"
status: active
created: 2026-12-24
activated: 2026-12-24
---

# MS-0046 — Demo-driven engine performance: real workloads to synthetic benchmarks

## Goal

Systematically capture, profile, and eliminate real multi-second engine bottlenecks observed in
realistic 1M–10M-row e-shop workloads (storefront multi-facet filtering, JSON `specs` facets,
mixed-direction `ORDER BY ... LIMIT`, FTS typeahead/search with filters and facets, HTAP dashboard
`JOIN` + `GROUP BY`, and multi-million-row bulk seeding + index build), turning every bottleneck
into a deterministic, schema-independent synthetic benchmark in `rizzdb-bench` and optimizing the
general-purpose engine (never special-casing demo schemas or queries).

## Guardrails (Non-Negotiable)

- **Zero compromise on correctness:** Every optimization must preserve exact MVCC snapshot
  isolation, SQL semantics (`NULL`, types, tie-breaking, error codes), cancellation, and resource
  bounds, verified by differential/oracle and spill tests.
- **One unified path over special-case fast paths:** Always prefer strengthening one clean,
  general-purpose planner/operator/index execution path rather than adding narrow special-case
  branches for specific query shapes, schemas, or demo patterns.

## Exit criteria

1. **Real-workload profile, reference baselines, and synthetic suite landed (`IS-2wp7`):**
   Every user-facing flow of the 1M-product `demo-shop` is profiled over `pgwire` (`EXPLAIN ANALYZE`,
   latency, peak RSS), distilled into a schema-independent synthetic benchmark suite
   (`crates/rizzdb-bench/suites/catalog/`), and measured head-to-head against PostgreSQL 19 and
   DuckDB (100% SHA-256 row-digest parity) on `c3-standard-4-lssd` (`ms46-baseline`).
2. **Bounded Top-N heap sort, mixed-direction prefix stop, and tight-memory spill (`IS-8kbr`):**
   Mixed-direction `ORDER BY col DESC, id ASC LIMIT 24` over 1M rows completes under
   `--query-memory-limit-mb 256` (and a tight 32 MiB spill test) with `0` `53200` OOM errors and
   `>= 10x` latency speedup vs `ms46-baseline`; unbounded 1M-row `ORDER BY` under tight shared
   memory spills cleanly to disk instead of returning `53200`.
3. **Facet, JSON-facet, FTS, and HTAP join speedups via general-purpose unified paths
   (`IS-b3s7`, `IS-6tyv`, `IS-t3px`):**
   On the 1M-row synthetic `catalog` suite (and verified end-to-end on 1M-product `demo-shop` over
   `pgwire` with `--query-memory-limit-mb 256`):
   - Indexed scalar and JSON `GROUP BY ... COUNT(*)` facet queries achieve `>= 10x` speedup vs
     `ms46-baseline` (target `< 50 ms` warm median on `c3-standard-4-lssd`).
   - Filtered `FTS + ORDER BY ... LIMIT` and `FTS + facet` queries achieve `>= 5x` speedup vs
     `ms46-baseline`.
   - HTAP `JOIN + GROUP BY + ORDER BY ... LIMIT` achieves `>= 5x` speedup vs `ms46-baseline`.
4. **Fast bulk-load & parallel single-pass index build (`IS-xsxs`):**
   Seeding the 1M-product catalog (tables + all secondary/JSON/FTS indexes) drops from the ~5 min
   baseline to `<= 60 s` on 4 vCPU (`c3-standard-4-lssd`, `>= 5x` speedup), with head-to-head
   load/index breakdown against PostgreSQL 19 and DuckDB recorded, and 10M-product seeding verified
   end-to-end (wall time, peak RSS within budget, disk footprint).
5. **Zero correctness, performance, or readiness regressions:**
   - Interleaved `scripts/bench-smoke.py` A/B on `c3-standard-4-lssd` (`ms46-close`) shows
     `<= 10%` regression on all standing metrics, zero `explain_*` plan regressions, and 100%
     row-digest parity.
   - Full `.github/workflows/nightly.yml` green on the milestone-closing commit.
   - All 13/13 core subsystems remain `Readiness >= 7.0` (`cargo xtask health` before → after delta
     recorded and `docs/project/readiness-rubric.md` updated).

## Protocol

- **Decision-grade host:** One-shot GCE `c3-standard-4-lssd` Spot VM (4 vCPU, 16 GiB RAM, 375 GB
  local NVMe SSD) launched via `gh workflow run bench.yml -f suite=ms46-baseline` (pre-optimization
  baseline) and `ms46-close` (post-optimization measurements + interleaved A/A and A/B via
  `scripts/bench-smoke.py`). Spend stays within standing limits (`<= $5` per launch, ~\$1 total).
- **Datasets:**
  - Deterministic 1M-row schema-independent synthetic suite (`crates/rizzdb-bench/suites/catalog/`)
    covering scalar/JSON facets, mixed-direction Top-N, banded range `COUNT(*)`, FTS + filters +
    sort/facets, HTAP join + `GROUP BY` + Top-N, and bulk-load + multi-index build.
  - 1M-product `demo-shop` (`Scale::Xl`) over `pgwire` (`--query-memory-limit-mb 256`), plus
    10M-product seed verification (`IS-xsxs`).
- **Repetitions & metrics:** 3 warmups + 15 measured runs per query; report warm median (p50) and
  p95 latency, `EXPLAIN ANALYZE`, `peak_rss_kb`, per-phase load/index build seconds, and SHA-256
  row-digest cross-checks against PostgreSQL 19 and DuckDB `v1.5.6`.
- **Server boundary verification:** All SQL exit criteria are verified against `rizzdb-server` over
  `pgwire` (not solely embedded `Database::execute`).

## Scope

In scope (6 issues executed sequentially):

1. `IS-2wp7` — Real-workload 1M profile, PG 19 and DuckDB baselines, and catalog synthetic suite.
2. `IS-8kbr` — Bounded Top-N heap sort, mixed-direction ordered-index prefix stop, and `RunSorter`
   spill headroom under tight `query_memory_limit`.
3. `IS-b3s7` — Unified SQL bitmap and JSON-bitmap aggregate and facet pushdown (`COUNT(*)`,
   `GROUP BY`, `specs->>'...'`, `BANDS(...)`, and shredded JSON projection on index reads).
4. `IS-6tyv` — Unified FTS candidate intersection, ordered-stop prefiltering (`Prefilter::Rows`),
   and FTS count/facet integration.
5. `IS-t3px` — HTAP `JOIN` + `GROUP BY` pre-aggregation pushdown and functional-dependency late PK
   lookup.
6. `IS-xsxs` — Fast single-pass parallel index build and bulk-load (Tantivy-style bounded FTS
   spilling, parallel mutable bitmap/JSON-bitmap builds, parallel `ORDERED` backfill, single-pass
   multi-index scan, streaming ascending `BulkKeySorter`, and 10M-product seed target).

Out of scope: multi-core morsel-parallel query execution (`MS-0010`), native vector search
(`MS-0043`), external app stacks (`MS-0035`), and on-disk format freeze / replication (`MS-0025`).
