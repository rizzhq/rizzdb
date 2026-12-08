---
id: ISS-9g20
title: "Project indexed columns during secondary index builds and avoid redundant JSON round-trips"
status: planned
priority: P1
depends: []
created: 2026-12-08
---

# ISS-9g20 — Project indexed columns during secondary index builds and avoid redundant JSON round-trips

## Goal

Profiling a 1,000,000-product bulk load (`rizzdb-demo-shop --scale 1m --seed-only`) shows that secondary index builds perform **3,000,000 full `JsonShredded -> JSON` reconstructions (29.9 s)** and redundant `serde_json::from_str` re-parses:

1. **`IndexWriter::build_from` (`crates/rizzdb-index/src/writer.rs`, `crates/rizzdb-txn/src/table.rs`):** `RowSource::rows(ts)` scans `Projection::Rows` (every column of the table) even when the bitmap/ordered index only references scalar columns. On `products`, building `idx_products_facets` (7 scalar columns, not `specs`) decodes and reconstructs all 1,000,000 `specs` JSON objects (~10 s) and discards them.
2. **`build_json_bitmap_from_table` (`crates/rizzdb-txn/src/json_bitmap.rs`):** Scans `Projection::Rows` (all 13 columns instead of just `specs`), reconstructs 1,000,000 `specs` JSON strings (~10 s), and immediately re-parses each JSON string with `serde_json::from_str` (`json_flatten_scalars`) to build the bitmap index (26.4 s total).
3. **`build_fts_from_table` (`crates/rizzdb-txn/src/fts.rs`):** Scans `Projection::Rows` (all 13 columns instead of the indexed text/JSON columns), reconstructs 1,000,000 `specs` JSON strings (~10 s), and immediately re-parses each JSON string with `serde_json::from_str` in `append_col_text`.

When this issue closes:
- `RowSource` / `IndexWriter::build_from` projects only the columns referenced by the index (`Projection::Columns`) on column-primary tables instead of decoding unindexed columns (`specs`, `tags`, etc.).
- `build_json_bitmap_from_table` and `build_fts_from_table` scan only the indexed columns (`Projection::Columns`), and extract flattened JSON scalar/text values without unnecessary full-row decoding or redundant JSON string round-trips where `JsonShredded` subcolumns are available (falling back cleanly to general JSON parsing for non-shredded chunks, residuals, and memtable rows).
- Tests verify exact parity with full-row builds across row-primary and column-primary tables, shredded and non-shredded JSON chunks, residuals, NULLs, and MVCC deltas.
