---
id: IS-xsxs
title: "Fast parallel index build and bulk-load (10M-product seed target vs PG/DuckDB)"
status: planned
priority: P1
milestone: MS-0046
depends: [IS-t3px]
created: 2026-12-24
---

# IS-xsxs — Fast parallel index build and bulk-load (10M-product seed target vs PG/DuckDB)

## Goal

Seeding the 1,000,000-product `demo-shop` dataset (`Scale::Xl`, 14 tables, 42 secondary/FTS/JSON
indexes) currently takes **~5 minutes** on 2 vCPUs (~45 s for bulk-loading all table rows, and
**~4+ minutes** for sequential secondary index creation — dominated by `CREATE INDEX ... USING
FULLTEXT (sku, name, brand, color, tags, specs)` and `USING BITMAP (specs)`). Scaling to a
10,000,000-product demo catalog would take ~50 minutes today.

## Scope

1. **Reference-first benchmark (before optimizing):**
   Measure a smaller representative slice (e.g., 100k–500k products with equivalent schema, B-tree,
   GIN/FTS, and JSON indexes) head-to-head against PostgreSQL 19 (with ParadeDB/GIN) and DuckDB
   on a dedicated bench host, breaking down table load vs. per-index build time.
2. **Parallelize and optimize index backfill:**
   - Single-pass multi-index scan per table (read `products` once and feed bitmap, JSON-bitmap,
     ordered, and FTS builders together instead of scanning 1M–10M rows separately per index).
   - Multi-threaded tokenization / posting-list build for `FULLTEXT` and parallel sort/build for
     `ORDERED` / `BITMAP` indexes (matching PostgreSQL's parallel `CREATE INDEX` and Tantivy's
     multi-threaded indexer).
   - Add a `10M` seed preset (`Scale::TenM` or parameterized `--products N`) and verify end-to-end
     10M-product seed time and disk footprint.
