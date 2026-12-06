---
id: ISS-0132
title: "Cross-DB e-shop domain benchmark against PostgreSQL and SQLite"
status: done
priority: P1
milestone: MS-0013
depends: [ISS-0131]
created: 2026-12-06
closed: 2026-12-06
---

# ISS-0132 — Cross-DB e-shop domain benchmark against PostgreSQL and SQLite

## Goal

Provide a reproducible cross-database benchmark harness running the identical complete e-shop
storefront + administration OLTP and live HTAP workload against RizzDB (over pgwire),
PostgreSQL 16, and SQLite (WAL + `synchronous=FULL`), verifying exact result agreement across
engines, exporting OTLP telemetry into `rizzdb-otel`, and recording measured numbers.

## Outcome

- Implemented `scripts/bench/eshop_crossdb.py` (with `psycopg` v3 support + zero-dependency
  pure-Python pgwire fallback, deterministic cross-engine fingerprint verification, and
  `--otlp-endpoint` export), `scripts/tests/eshop_crossdb_test.py`, and
  `.github/workflows/eshop-crossdb.yml` (`set -euo pipefail`).
- Executed the live 3-way benchmark on GitHub Actions (`E-Shop Cross-DB Benchmark` run
  `47717379755`, commit `afb51c8`, `products=2000`, `users=2000`, `orders=6000`, `ops=200`,
  `results_agree = true`, identical SHA-256 `d1a2f1f088e4d0e3` across all three engines, live
  OTLP export verified into `rizzdb-otel`) and recorded the full comparison in
  [eshop-crossdb-results.md](../experiments/eshop-crossdb-results.md):
  - RizzDB over pgwire outperformed PostgreSQL 16 on 6 of 7 scenarios (`1.31x–1.87x` lower p50
    latency across PDP+reviews, hot-SKU ACID checkout, order fulfillment, inventory restock,
    and review submission).
  - On `admin_htap_dashboard` (live zero-ETL HTAP analytics right after OLTP writes), RizzDB
    (`0.992 ms` p50, `1,001 op/s`) was **3.71x faster than PostgreSQL 16** (`3.685 ms`) and
    **4.70x faster than in-process SQLite WAL** (`4.660 ms`).
