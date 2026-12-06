---
id: MS-0013
title: "Complete e-shop with administration and cross-DB benchmark"
status: done
created: 2026-12-06
closed: 2026-12-06
---

# MS-0013 — Complete e-shop with administration and cross-DB benchmark

## Goal

A complete e-shop application — storefront plus administration — covering users and roles,
the full order lifecycle (cart, concurrent inventory reservation, checkout, fulfillment,
cancellation/returns), warehouse stock, logistics, product reviews, and real-time admin
analytics, backed by RizzDB and benchmarked head-to-head against alternative databases
(PostgreSQL, SQLite) on the same domain scenarios.

## Exit criteria

- **E1 (Full operational schema & ACID workflows):** Storefront + Admin cover users & roles,
  persistent cart, full order lifecycle (`pending -> paid -> packed -> shipped -> delivered ->
  returned` + `cancelled` with atomic stock restoration), multi-warehouse inventory ledger,
  shipment tracking synced to orders, product reviews + moderation recalculating product
  ratings, and live zero-ETL admin HTAP overview — verified under concurrent hot-SKU checkout
  contention with zero oversells.
- **E2 (Interactive Storefront & 6-Tab Admin UI):** PDP Customer Reviews, Order Detail &
  Audit Timeline modal, and `/admin` console (`Overview`, `Orders`, `Inventory`, `Logistics`,
  `Users`, `Reviews`) pass `node --check` and a headless Playwright + Chrome walkthrough with
  zero console/page errors and visually verified screenshots.
- **E3 (Reproducible Cross-DB Domain Benchmark):** `scripts/bench/eshop_crossdb.py` runs the
  identical 7-scenario storefront + admin OLTP/HTAP workload across RizzDB (pgwire),
  PostgreSQL 16, and SQLite (WAL + `synchronous=FULL`), verifies exact cross-engine result
  agreement (`results_agree == true`), and exports OTLP telemetry into `rizzdb-otel`.
- **E4 (Recorded Results):** Measured 3-way numbers (RizzDB pgwire vs PostgreSQL 16 vs SQLite)
  are recorded in `docs/experiments/eshop-crossdb-results.md`.

## Protocol

1. Run `cargo test -p rizzdb-demo-shop --test admin_lifecycle` and headless Playwright + Chrome
   walkthrough across PDP Reviews, Order Detail modal, and all 6 Admin sub-tabs.
2. Run `.github/workflows/eshop-crossdb.yml` (3-way RizzDB pgwire vs PostgreSQL 16 vs SQLite +
   live `rizzdb-otel`) and record exact results in `docs/experiments/eshop-crossdb-results.md`.
3. Verify `scripts/check-scripts.py`, `scripts/records.py check`, and full workspace checks.

## Outcome

All four exit criteria met on 2026-12-06:

- **E1–E2 (`ISS-0131`):** Extended `rizzdb-demo-shop` with 7 operational tables, ACID order
  lifecycle & stock restoration, multi-warehouse inventory ledger, shipment->order sync,
  reviews + moderation, user/role admin, PDP Reviews, Order Detail & Timeline modal, and the
  6-tab `/admin` console. Verified via `admin_lifecycle` (including 10-thread hot-SKU checkout
  contention conservation) and Playwright + Chrome walkthrough (`0` console/page errors, 8
  screenshots visually inspected).
- **E3–E4 (`ISS-0132`):** Verified 3-way GitHub Actions benchmark (`47717379755`,
  `results_agree = true`, SHA-256 `d1a2f1f088e4d0e3`, live OTLP export to `rizzdb-otel`)
  recorded in [eshop-crossdb-results.md](../experiments/eshop-crossdb-results.md).
