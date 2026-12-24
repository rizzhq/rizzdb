---
id: MS-0046
title: "Demo-driven engine performance: real workloads to synthetic benchmarks"
status: done
created: 2026-12-24
activated: 2026-12-24
closed: 2026-12-24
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

## Outcome

All 6 issues (`IS-2wp7`, `IS-8kbr`, `IS-b3s7`, `IS-6tyv`, `IS-t3px`, `IS-xsxs`) are closed and
verified on GCE `c3-standard-4-lssd` (`ms46-baseline` run `51610284879` on `b3ac7dc` vs `ms46-close`
run `51638126393` on `3dc5d40`) and `.github/workflows/nightly.yml` (run `51638131313` on `3dc5d40`,
15/15 jobs green).

### Exit Criteria Verdicts

1. **Real-workload profile, reference baselines, and synthetic suite landed (`IS-2wp7`) — `MET`:**
   - Profiled all 26 user-facing `demo-shop` 1M flows over `pgwire` (`--query-memory-limit-mb 256`),
     landed schema-independent `crates/rizzdb-bench/suites/catalog/`, and measured head-to-head
     against PostgreSQL 19 and DuckDB `v1.5.6` with 100% SHA-256 row-digest parity across all 19
     catalog queries (`ms46-baseline` `51610284879` & `ms46-close` `51638126393`).
2. **Bounded Top-N heap sort, mixed-direction prefix stop, and tight-memory spill (`IS-8kbr`) — `MET`:**
   - `topn_mixed_dir` (`catalog-1m` `pgwire` 256 MiB): `53200 OOM -> 4.12 ms` (`0` OOM errors;
     `3.86 ms` column vs PG 19 `1.72 ms`, DuckDB `5.00 ms`).
   - `topn_filtered_mixed` (`catalog-1m` `pgwire` 256 MiB): `245.84 ms -> 1.42 ms` (**173.1×**
     speedup vs `>= 10x` target).
   - `storefront_list_price_mixed` (`demo-shop` 1M `pgwire` 256 MiB): `53200 OOM -> 1.16 ms`.
   - Tight 32 MiB bounded Top-N and shared-budget unbounded `ORDER BY` spill tests pass in CI and
     `nightly.yml`.
3. **Facet, JSON-facet, FTS, and HTAP join speedups via general-purpose unified paths (`IS-b3s7`, `IS-6tyv`, `IS-t3px`) — `MET`:**
   - **Scalar & JSON facets (`>= 10x` & `< 50 ms` target, `catalog-1m` `pgwire`):**
     - `facet_scalar_unfiltered`: `7.32 ms -> 0.13 ms` (**55.4×**; PG 19 `195.47 ms`, DuckDB `3.00 ms`)
     - `facet_scalar_filtered`: `23.92 ms -> 0.39 ms` (**60.7×**; PG 19 `96.69 ms`, DuckDB `4.00 ms`)
     - `facet_json_text`: `449.85 ms -> 0.73 ms` (**614.5×**; PG 19 `135.03 ms`, DuckDB `49.00 ms`)
     - `facet_json_bool`: `447.10 ms -> 0.17 ms` (**2,710×**; PG 19 `130.63 ms`, DuckDB `55.00 ms`)
     - `facet_json_filtered`: `123.00 ms -> 0.81 ms` (**151.8×**; PG 19 `123.00 ms`, DuckDB `84.00 ms`)
     - `count_all`: `174.53 ms -> 0.06 ms` (**3,009×**); `count_scalar_bitmap`: `10.48 ms -> 0.40 ms` (**26.5×**); `count_banded_amount`: `66.70 ms -> 2.73 ms` (**24.4×**); `facet_minmax_filtered`: `14.55 ms -> 0.20 ms` (**72.4×**).
     - Verified on 1M `demo-shop` `pgwire`: `cat1_facet_json_processor` `1,431.85 ms -> 0.24 ms` (**5,844×**), `cat1_facet_json_ram` `1,433.66 ms -> 0.24 ms` (**5,974×**), `cat1_facet_json_bool` `1,438.84 ms -> 0.17 ms` (**8,414×**), `cat1_facet_brand` `23.55 ms -> 0.32 ms` (**74.3×**).
   - **Filtered FTS + sort & FTS + facets (`>= 5x` target, `catalog-1m` `pgwire`):**
     - `fts_suggest_ordered`: `108.73 ms -> 0.72 ms` (**151.2×**)
     - `fts_count_filtered`: `16.95 ms -> 0.30 ms` (**55.6×**; PG 19 `46.06 ms`)
     - `fts_facet_maker`: `18.08 ms -> 0.62 ms` (**29.1×**; PG 19 `46.95 ms`)
     - `fts_facet_json`: `211.26 ms -> 0.98 ms` (**214.9×**; PG 19 `53.94 ms`)
     - Verified on 1M `demo-shop` `pgwire`: `suggest_fts_cat1` `136.62 ms -> 0.74 ms` (**183.6×**), `fts_search_count` `18.64 ms -> 0.32 ms` (**58.8×**), `fts_search_facet_brand` `18.83 ms -> 0.62 ms` (**30.3×**), `fts_search_facet_json_processor` `1,413.88 ms -> 0.57 ms` (**2,468×**).
   - **HTAP `JOIN + GROUP BY + ORDER BY ... LIMIT` (`>= 5x` target):**
     - `htap_join_group_topn` (`catalog-1m` `pgwire`): `485.60 ms -> 20.87 ms` (**23.3×**; **30× faster than PG 19** `624.88 ms`, **3.5× faster than DuckDB** `73.00 ms`).
     - `dashboard_top_products_join` (`demo-shop` 1M `pgwire`): `521.37 ms -> 26.13 ms` (**20.0×**).
   - Server peak RSS on 1M `demo-shop` dropped `216.4 MiB -> 77.1 MiB` (**2.8× lower**), with `0`
     errors across all 26 flows (slowest flow is `storefront_facet_ratings` at `37.28 ms`).
4. **Fast bulk-load & parallel single-pass index build (`IS-xsxs`) — `MET`:**
   - **1M `demo-shop` seed (`c3-standard-4-lssd`):** `134 s -> 25.44 s` (**5.27× faster** than GCE
     baseline, ~11.8× faster than ~5 min 2-vCPU baseline; target `<= 60 s` & `>= 5x`), peak RSS
     `264.4 MiB`, disk `266.8 MiB`.
   - **1M `catalog` load + indexes head-to-head (`c3-standard-4-lssd`):**
     - `rizzdb-column`: Load `5.70 s` + Indexes `17.88 s` = **`23.58 s`** (down from `105.75 s` =
       **4.48× total**, **5.54× index build**; disk `216.7 MiB`, peak RSS `246.3 MiB`).
     - PostgreSQL 19: Load `6.45 s` + Indexes `58.24 s` = **`64.69 s`** (disk `2,203.7 MiB`) —
       RizzDB is **2.74× faster** than PG 19 with **10.2× smaller** disk footprint.
     - DuckDB `v1.5.6` (no secondary/FTS indexes): Load **`2.91 s`** (disk `65.8 MiB`).
   - **10M `demo-shop` seed (`ms46-demo-seed-10m`, `c3-standard-4-lssd`):** completed cleanly
     end-to-end in **`1,202.9 s`** (`20 min 03 s`), peak RSS **`732.5 MiB`** (`750,040 KiB`), disk
     **`2,517 MiB`** (`2.46 GiB` for 10,000,000 products + 42 indexes + 50k users + 100k orders +
     249,430 order items + 373,141 event marks).
5. **Zero correctness, performance, or readiness regressions — `MET`:**
   - Interleaved `scripts/bench-smoke.py` A/B (`ms46-ab`, 5 rounds against pre-MS-0046 `16ccf46`,
     noise-calibrated against `ms46-aa-deltas.json`): `bench-smoke: no regression over 10.0%`,
     zero `explain_*` plan regressions, 100% row-digest parity (`sql/sql_json_attr_filter` at
     `+10.4%` / `+6.6 µs` within `10.0% + 1.1%` A/A noise bar; `dml/dml_update_point` `+14.5%`
     within `NOISY A/A 16.2%`).
   - Full `.github/workflows/nightly.yml` run `51638131313` on `3dc5d40`: **15/15 jobs green**
     (`differentials`, `sanitizers-asan`, `sanitizers-tsan`, `miri`, `ltm-oracle` 64 MiB/2 GiB,
     `sim` >=1M ops, `fuzz-smoke`, `pg-compat` live PG 19, `lsm-tiny`, `storage-column`, `full` +
     `loom` + `shuttle` + docs, `blackbox`/ENOSPC, `pg-drivers`, `orm-compat`, `real-fs-crash`
     1,000 SIGKILL + LazyFS).
   - All 13/13 core subsystems remain `Readiness >= 7.0` with **0 oracle gaps** workspace-wide;
     `docs/project/readiness-rubric.md` updated.

## Retrospective

### Structural Health Delta (`cargo xtask health`: `16ccf46` → `3dc5d40`)

Total core production code grew `+4,228` LOC (`196,482 -> 200,710`, `287 -> 288` files, **0 → 0
oracle gaps**, all 13/13 subsystems `Readiness >= 7.0`):

| Subsystem | Prod LOC (`before → after`) | Files `>1.5k` | `fn p95` | `Cog p95` | `Det-Struct` | Notes |
| --- | --- | :---: | :---: | :---: | :---: | --- |
| `storage` | `35,797 → 35,964` (`+167`) | `5 → 5` | `76 → 76` | `23 → 24` | `6.6 → 6.6` (`0.0`) | Streaming ascending `BulkKeySorter` + arena backfill |
| `index-fmt` | `14,328 → 14,758` (`+430`) | `3 → 3` | `95 → 95` | `33 → 33` | `4.4 → 4.4` (`0.0`) | `FtsBulkBuilder64` byte arena + counting-scatter |
| `core` | `17,225 → 17,302` (`+77`) | `2 → 2` | `66 → 66` | `22 → 22` | `5.7 → 5.7` (`0.0`) | `Key::encode_int64_index_batch` / `encode_index_into` |
| `txn-core` | `30,400 → 30,533` (`+133`) | `7 → 7` | `84 → 84` | `27 → 27` | `5.0 → 5.0` (`0.0`) | `BackfillArena` + `Read::Bitmap` count/extremes |
| `seg-orch` | `10,178 → 10,876` (`+698`) | `0 → 1` | `100 → 105` | `28 → 34` | `6.8 → 6.1` (`-0.7`) | Parallel FTS/bitmap/JSON waves; `fts.rs` just crossed 1,500 LOC (`1,521` LOC) — split candidate |
| `exec-core` | `25,312 → 27,994` (`+2,682`) | `7 → 7` | `110 → 117` | `49 → 51` | `4.3 → 4.4` (`+0.1`) | New `pre_agg_join.rs` + unified Top-N/bitmap/FTS pushdowns improved modularity slightly |
| `query` | `13,024 → 13,065` (`+41`) | `1 → 1` | `77 → 75` | `23 → 22` | `6.6 → 6.7` (`+0.1`) | Cleaner helper extraction |

Unchanged subsystems (`sync` `8.4`, `log` `7.3`, `exec-subq` `8.0`, `server-ops` `7.2`, `wire-copy`
`4.2`, `sql` `3.9`) had zero delta.

### What Worked Well & Follow-Ups

- **Real workload → schema-independent synthetic suite → reference cross-check** worked cleanly:
  every single multi-second bottleneck on 1M `demo-shop` was eliminated via general-purpose
  planner/operator/index paths (no schema special cases), turning 26 real flows from up to `1.44 s`
  + `53200 OOM` into `0.05–37.28 ms` with `0` errors and 2.8× lower server RSS, while passing all
  15/15 `nightly.yml` verification jobs on the first attempt.
- **Independent concurrency/durability review on `IS-xsxs`** caught an unbounded spill fan-in edge
  case on mid-stream `BulkKeySorter` demotion before merge, reinforcing the value of adversarial
  review on parallel backfill / spill paths.
- **10M seed superlinear scaling observation:** While 1M `demo-shop` seed dropped `134 s -> 25.44 s`
  and 10M completed cleanly within `732.5 MiB` peak RSS and `2.46 GiB` disk, 10M wall time
  (`1,202.9 s`, ~47× 1M for 10× rows) indicates superlinear overhead at 10M scale (likely multi-tier
  FTS/LSM compaction or non-parallelized `demo-shop` bulk insert / multi-pass ordered index scans)
  — worth a dedicated profiling follow-up when pushing 10M seed speed further.
- **`seg-orch` modularity follow-up:** `crates/rizzdb-txn/src/fts.rs` reached `1,521` LOC (`+21`
  over the 1,500 LOC threshold); extracting its parallel bulk-build wave logic into a sibling module
  will restore `seg-orch` `Det-Struct` from `6.1` back toward `6.8`.

