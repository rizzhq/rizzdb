---
id: ISS-e696
title: "Build JsonBitmapIndex and FtsIndex directly from JsonShredded subcolumns and dictionaries"
status: planned
priority: P1
depends: []
created: 2026-12-08
---

# ISS-e696 — Build JsonBitmapIndex and FtsIndex directly from JsonShredded subcolumns and dictionaries

## Goal

Even after projecting only indexed columns (`ISS-9g20`) and adding `FtsBulkBuilder` (`ISS-3dfw`), building the two JSON-consuming secondary indexes on 1,000,000 products still takes **31.7 s** on a 2-vCPU VM (`idx_products_specs = 12.9 s`, `idx_products_fts = 18.8 s`):

1. On column-primary tables, `products.specs` is already stored on disk as **48 typed, dictionary-encoded `JsonShredded` subcolumns** (`cpu`, `ram_gb`, `wifi`, …).
2. Yet `build_json_bitmap_from_table` (`crates/rizzdb-txn/src/json_bitmap.rs`) reconstructs 1,000,000 full JSON strings from those shredded subcolumns (~5–6 s) and immediately re-scans and hashes all ~11M `(path, scalar)` pairs back into `JsonBitmapIndex` (~7 s).
3. `build_fts_builder_from_table` (`crates/rizzdb-txn/src/fts.rs`) reconstructs the exact same 1,000,000 JSON strings a second time just to extract the leaf text values, and re-tokenizes identical low-cardinality dictionary strings (`brand`, `color`, `tags`, and shredded text subcolumns) 1,000,000 times instead of once per dictionary entry.

When this issue closes:
- Column-primary clean shredded `JsonShredded` chunks can be consumed directly by `JsonBitmapIndex` and `FtsIndex` bulk builds without reconstructing JSON strings (falling back cleanly to general JSON scanning for residual JSON, non-shredded chunks, memtable rows, and overlapping multi-run merges).
- `JsonBitmapIndex` provides a dictionary/batch ingestion fast path that resolves `(path, scalar) -> &mut RoaringBitmap` once per dictionary entry and appends `doc_id` with `RoaringBitmap::push`.
- `FtsBulkBuilder` accelerates dictionary-encoded text columns and shredded text subcolumns without redundant JSON reconstruction.
- Unit and integration tests verify exact byte-for-byte / query parity across shredded, non-shredded, residual, NULL, and mixed-run tables, while `idx_products_specs` and `idx_products_fts` build times drop substantially.

