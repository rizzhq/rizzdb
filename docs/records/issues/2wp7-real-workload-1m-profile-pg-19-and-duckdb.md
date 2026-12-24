---
id: IS-2wp7
title: "Real-workload 1M profile, PG 19 and DuckDB baselines, and catalog synthetic suite"
status: in-progress
priority: P1
milestone: MS-0046
depends: []
created: 2026-12-24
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
