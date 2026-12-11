---
id: ISS-egeb
title: "Optimize ordered-index plus JSON-filter Top-N pushdown and multi-index concurrent checkout throughput"
status: planned
priority: P2
milestone: MS-0022
depends: []
created: 2026-12-11
---

# ISS-egeb — Optimize ordered-index plus JSON-filter Top-N pushdown and multi-index concurrent checkout throughput

## Goal

The PostgreSQL + extensions evaluation (`ISS-pntd`, [pg-extensions-eval.md](../experiments/pg-extensions-eval.md))
exposed two concrete performance gaps on the 400k-row e-shop workload over `rizzdb-server`:

1. **`json_attr_filter` Top-N (`3.43 ms` vs. PostgreSQL `0.31–0.40 ms`):**
   `SELECT id, name, price_cents FROM products WHERE category_id = 1 AND specs->>'display' = 'oled' ORDER BY price_cents ASC, id ASC LIMIT 20`
   does not combine the ordered `(category_id, price_cents, id)` index scan with early-exit JSON
   filtering (or JSON bitmap pre-intersection), scanning and sorting all matching rows instead.
2. **8-client concurrent ACID checkout (`311 tx/s`, p99 `86.6 ms` vs. PG 16 `582 tx/s`, p99 `24.6 ms`):**
   Multi-statement checkouts updating column-primary `products` with 4 secondary indexes (ordered,
   bitmap, JSON bitmap, and FTS) plus inserting into 2 column-primary tables showed higher tail
   latency (`21.9 ms` p99 on `oltp_product_update_1c`) and lower 8-client throughput than PG 16 on
   a 2-vCPU host.

Profile both paths, push ordered-index streaming + JSON residual/bitmap evaluation under `LIMIT`,
and eliminate contention / tail spikes on multi-index column-primary updates.
