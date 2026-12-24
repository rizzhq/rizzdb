---
id: IS-2wp7
title: "Real-workload 1M profile, PG 19 and DuckDB baselines, and catalog synthetic suite"
status: done
priority: P1
milestone: MS-0046
depends: []
created: 2026-12-24
closed: 2026-12-24
---

# IS-2wp7 — Real-workload 1M profile, PG 19 and DuckDB baselines, and catalog synthetic suite

## Goal

Capture a reproducible, decision-grade pre-optimization baseline for `MS-0046` by:

1. Profiling every user-facing flow of the 1M-product `demo-shop` (`Scale::Xl`) over `pgwire`
   (`--query-memory-limit-mb 256`), recording `EXPLAIN ANALYZE`, wall latency, and peak RSS.
2. Distilling every real bottleneck into a deterministic, schema-independent synthetic SQL suite
   under `crates/rizzdb-bench/suites/catalog/` (covering scalar/JSON facets, mixed-direction Top-N
   `ORDER BY ... LIMIT`, banded range `COUNT(*)`, FTS + filters + sort/facets, HTAP `JOIN` +
   `GROUP BY` + Top-N, and bulk-load + multi-index build timing/RSS).
3. Measuring the synthetic `catalog` suite head-to-head against PostgreSQL 19 and DuckDB `v1.5.6`
   with automated SHA-256 row-digest parity, and landing GCE `ms46-baseline` / `ms46-close` suites
   in `scripts/bench/gce_startup.py` (with recorded fixture tests) and running `ms46-baseline` on
   `c3-standard-4-lssd` via `gh workflow run bench.yml`.

## Scope

- Extend `rizzdb-sqlbench load` to emit `peak_rss_kb` and per-phase load/index timings cleanly.
- Add `crates/rizzdb-bench/suites/catalog/` (`schema.sql`, `after.sql`, `read.json`, plus a
  deterministic TSV generator & cross-DB PG 19 / DuckDB / RizzDB runner under `scripts/bench/`).
- Add `ms46-baseline` and `ms46-close` suites to `scripts/bench/gce_startup.py` (installing
  PostgreSQL 19 via PGDG and pinned DuckDB `v1.5.6`) and update
  `scripts/tests/fixtures/gce_startup_suites.json`.
- Run local 1M `demo-shop` (`pgwire`) profiling + `gh workflow run bench.yml -f suite=ms46-baseline`
  and record the baseline figures and `EXPLAIN ANALYZE` findings in `## Outcome`.

## Outcome

Delivered as specified on commit `b3ac7dc` (push CI green across `CI`, `Records`, `Scripts`, and
`Deploy demo`; decision-grade GCE `c3-standard-4-lssd` Spot run `ms46-baseline-20261224-b3ac7dc-1`,
GitHub Actions run `51610284879`, status `ok`, PostgreSQL `19.0 (Debian 19.0-2.pgdg12+1)`, DuckDB
`v1.5.6`):

- Added `peak_rss_kb` telemetry to `rizzdb-sqlbench load` (`crates/rizzdb-bench/src/bin/sqlbench.rs`).
- Added deterministic, schema-independent 1M-row synthetic suite
  `crates/rizzdb-bench/suites/catalog/` (`schema.sql`, `after.sql`, `read.json`), cross-engine
  runner & `pgwire` profiler `scripts/bench/catalog_bench.py` (+ `scripts/tests/catalog_bench_test.py`),
  and GCE `ms46-baseline` / `ms46-close` suites in `scripts/bench/gce_startup.py`.

### GCE `c3-standard-4-lssd` Baseline (`ms46-baseline`, 1M `entries` + 125k `line_records`)

- **Load & footprint:** RizzDB `column` `6.61 s` load + `99.14 s` indexes = `105.75 s` total
  (`216.7 MiB` disk, `162.9 MiB` peak RSS); PostgreSQL 19 `6.45 s` load + `57.99 s` indexes =
  `64.45 s` total (`2,203.7 MiB` disk, `10.2x` larger than RizzDB); DuckDB `v1.5.6` `2.95 s` load
  (`65.5 MiB` disk, no secondary/FTS indexes).
- **1M `demo-shop` (`Scale::Xl`) seed:** `132.93 s` (`98%` CPU on 4 vCPU, `266.8 MiB` disk,
  `178.6 MiB` peak RSS).
- **100% SHA-256 row-digest parity (`OK`)** across all 19 queries on all succeeding engines.
- **Key warm p50 latencies (ms, `--query-memory-limit-mb 256`):**
  - `topn_mixed_dir`: RizzDB **OOM `53200`** (`265.5 MB > 256 MiB`) vs PG19 `1.74` / DuckDB `5.00`
    (`demo-shop` `storefront_list_price_mixed`: **OOM `53200`**).
  - `topn_filtered_mixed`: RizzDB `245.84` vs PG19 `0.40` / DuckDB `8.00`.
  - `count_all`: RizzDB `174.53` (`demo-shop` `health_count_products`: `175.07`, 0-col scan loop
    overhead!) vs PG19 `45.95` / DuckDB `0.00`.
  - `count_scalar_bitmap` / `count_banded_stock` / `count_banded_amount`: RizzDB `10.48` / `29.56` /
    `66.70` (`demo-shop` `cat1_count`: `41.92`, `dashboard_low_stock_count`: `30.95`).
  - `facet_json_text` / `facet_json_bool` / `facet_json_filtered`: RizzDB `449.85` / `447.10` /
    `123.00` vs PG19 `138.01` / `137.66` / `125.27` / DuckDB `49.00` / `55.00` / `84.00`
    (`demo-shop` `cat1_facet_json_processor` / `ram` / `bool`: `1,431.85` / `1,433.66` / `1,438.84`!).
  - `facet_minmax_filtered`: RizzDB `14.55` vs PG19 `0.12` / DuckDB `4.00`.
  - `fts_suggest_ordered` / `fts_facet_json`: RizzDB `108.73` / `211.26` vs PG19 `0.10` / `57.93`
    (`demo-shop` `suggest_fts_cat1`: `136.62`, `fts_search_facet_json_processor`: `1,413.88`!).
  - `htap_join_group_topn`: RizzDB `485.60` vs PG19 `640.72` / DuckDB `74.00`
    (`demo-shop` `dashboard_top_products_join`: `521.37`).

Every major bottleneck maps directly onto `IS-8kbr`, `IS-b3s7` (adding 0-column `COUNT(*)` and
filtered `MIN`/`MAX` stop pushdown), `IS-6tyv`, `IS-t3px`, and `IS-xsxs`.

