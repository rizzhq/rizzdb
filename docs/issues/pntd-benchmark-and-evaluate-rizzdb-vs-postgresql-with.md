---
id: ISS-pntd
title: "Benchmark and evaluate RizzDB vs PostgreSQL with search and analytics extensions"
status: done
priority: P1
depends: []
created: 2026-12-11
closed: 2026-12-11
---

# ISS-pntd — Benchmark and evaluate RizzDB vs PostgreSQL with search and analytics extensions

## Goal

Per [docs/positioning.md](../positioning.md), **PostgreSQL + extensions** (not vanilla PostgreSQL
alone) is RizzDB's most realistic competitor for single-node cloud applications. Build a
reproducible head-to-head benchmark on a realistic e-shop / SaaS HTAP + Search + JSON workload
comparing:

1. **RizzDB (`rizzdb-server`, pgwire)** — column-primary operational tables + ordered, bitmap/facet,
   and `USING FULLTEXT` indexes on one MVCC core;
2. **PostgreSQL 16 (vanilla)** — B-tree + `tsvector` GIN + `JSONB` baseline;
3. **ParadeDB (`paradedb/paradedb`, PostgreSQL + `pg_search`)** — Tantivy BM25 search & facet
   extension inside PostgreSQL;
4. **PostgreSQL + `pg_duckdb` (`pgduckdb/pgduckdb`)** — DuckDB vectorized analytics over PG heap
   tables;
5. **PostgreSQL + `pg_mooncake` (`mooncakelabs/pg_mooncake`)** — real-time Iceberg/Parquet
   columnstore mirror + DuckDB analytics.

## Outcome

Delivered reproducible 5-engine benchmark harness
[scripts/bench/pg_extensions_bench.py](../../scripts/bench/pg_extensions_bench.py) and full
evaluation report [docs/experiments/pg-extensions-eval.md](../experiments/pg-extensions-eval.md).

- **Measurement protocol & gate:** 400k-row dataset (`50k products`, `100k orders`,
  `250k order_items`) over TCP loopback (`psycopg 3.3.10`), one engine at a time on local 2-vCPU
  DevBox (`Intel Xeon @ 2.30 GHz`, 7.8 GiB RAM, Docker `29.10.0`, plain release `rizzdb-server`).
  `results_agree = true` across all 5 deterministic queries and identical `fts_plus_facets` counts
  on all 5 engines. Local script checks passed (`scripts/check-scripts.py` including `ruff`,
  `py_compile`, `shellcheck`, and all 18 script tests; `scripts/records.py check`;
  `cargo xtask check-disallowed`).
- **Key findings:**
  - **RizzDB** is the only engine in the 5-way test delivering fast search (`0.882 ms` 2-term BM25,
    `0.268 ms` FTS+facets), fast columnar HTAP (`4.8–44.1 ms`, 2.0–7.1× faster than PG 16 /
    ParadeDB), `0.0 ms` cross-session freshness on both FTS and HTAP, and the smallest footprint by
    far (`46.18 MiB` disk vs. `171–235 MiB` = 3.7–5.1× smaller; `83.7 MiB` peak RSS vs. `251.6 MiB`
    ParadeDB = 3.0× smaller).
  - **ParadeDB (`pg_search 0.28.0`)** accelerates broad/typo BM25 (`1.21 / 1.81 ms`), but leaves
    analytics at vanilla PG speed (`29–149 ms`), uses `3.0×` RizzDB's RAM, and imposes `-13%`
    concurrent OLTP overhead.
  - **`pg_duckdb 1.2.2`** over PG heap tables was `1.6–2.2×` slower than plain PG 16 on 3 of 4
    HTAP queries (`55–117 ms`, `241 ms` under 4 writers).
  - **`pg_mooncake 0.3.0`** delivers fast columnar analytics (`5.7–19.6 ms`), but requires separate
    `_col` table names, dual storage (`235.2 MiB`), exhibits `292.2 ms` cross-session visibility
    lag, rejects tables with PostgreSQL `GENERATED ... STORED` columns, and leaves search slow.
- **Follow-up issues filed:** `ISS-t53m` (FTS Top-K BM25 pushdown with deterministic `id ASC`
  tie-breaker) and `ISS-egeb` (ordered-index + JSON Top-N pushdown and multi-index concurrent
  checkout throughput).
