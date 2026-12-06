---
id: ISS-0132
title: "Cross-DB e-shop domain benchmark against PostgreSQL and SQLite"
status: in-progress
priority: P1
milestone: MS-0013
depends: [ISS-0131]
created: 2026-12-06
---

# ISS-0132 — Cross-DB e-shop domain benchmark against PostgreSQL and SQLite

## Goal

Provide a reproducible cross-database benchmark harness running the identical complete e-shop
storefront + administration OLTP and live HTAP workload against RizzDB (over pgwire),
PostgreSQL 16, and SQLite (WAL + `synchronous=FULL`), verifying exact result agreement across
engines, exporting OTLP telemetry into `rizzdb-otel`, and recording measured numbers.

## Scope

- `scripts/bench/eshop_crossdb.py` + `scripts/tests/eshop_crossdb_test.py`: 7 domain scenarios
  (`catalog_filter`, `pdp_and_reviews`, `checkout_hot_sku`, `order_fulfillment`,
  `inventory_restock`, `review_submit`, `admin_htap_dashboard`) with deterministic seed,
  cross-engine fingerprint agreement check (`results_agree`), and `--otlp-endpoint` export.
- `.github/workflows/eshop-crossdb.yml`: reproducible 3-way GitHub Actions run against live
  PostgreSQL 16 + `rizzdb-server` (pgwire via `psycopg` v3) + SQLite + `rizzdb-otel`.
- `docs/experiments/eshop-crossdb-results.md`: recorded local (RizzDB pgwire vs SQLite) and
  3-way CI (RizzDB pgwire vs PostgreSQL 16 vs SQLite) results.
