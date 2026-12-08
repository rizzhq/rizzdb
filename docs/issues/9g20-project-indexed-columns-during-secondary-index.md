---
id: ISS-9g20
title: "Project indexed columns during secondary index builds and avoid redundant JSON round-trips"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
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

## Outcome

- **Projected bitmap index builds (`crates/rizzdb-index/src/source.rs`, `crates/rizzdb-index/src/writer.rs`, `crates/rizzdb-txn/src/table.rs`, `crates/rizzdb-txn/src/index/maintain.rs`):**
  - Added `BatchChunk`, `BatchChunks`, and `RowSource::rows_projected` (implemented via `Projection::Columns` / `ReaderBatches` on `dyn TableReader`).
  - Updated `IndexWriter::build_from` to take the snapshot `TableDef` (`catalog.table_def(catalog.catalog_version_at(tb), def.table)`) and stream only the unique columns referenced by `shared.positions` through `load_batch`, skipping unindexed wide/JSON columns (such as `products.specs`) completely during bitmap index builds (`ADR-0008`).
- **Projected `JsonBitmap` and `FtsIndex` builds (`crates/rizzdb-txn/src/json_bitmap.rs`, `crates/rizzdb-txn/src/fts.rs`):**
  - Switched `build_json_bitmap_from_table` from `Projection::Rows` to `Projection::Columns` over the single JSON column.
  - Switched `build_fts_from_table` from `Projection::Rows` to `Projection::Columns` over the deduplicated indexed FTS columns and reused `title`/`body` scratch `String` buffers across rows.
- **Zero-DOM canonical JSON scanning & flat shredding (`crates/rizzdb-core/src/json.rs`, `crates/rizzdb-core/src/lib.rs`, `crates/rizzdb-index/src/json_bitmap.rs`):**
  - Added `JsonScalarRef<'a>` and `json_for_each_scalar` with a single-pass flat canonical JSON object scanner (borrowing unescaped string values zero-copy and individually unescaping escaped string values such as `"2.5\" SATA"`, falling back cleanly to `serde_json` for nested objects/arrays/escaped keys).
  - Updated `JsonBitmapIndex::insert_doc_json` to stream via `json_for_each_scalar` using `&str` path lookups and borrowed scalar lookups (eliminating per-row `String`/`Arc<str>` allocations on hits).
  - Updated `fts.rs::append_value_text` to stream JSON leaf strings via `json_for_each_scalar` without `serde_json::Value` DOM or `Vec<(String, Value)>` allocations.
  - Added `try_shred_flat_json_batch` fast path in `shred_json_batch` to shred flat uniform canonical JSON batches without allocating `serde_json::Value` DOM trees.
- **Measured 1M seed (`rizzdb-demo-shop --scale 1m --seed-only`, `--release`, 2-vCPU VM):**
  - Wall time: **154.3 s → 136.5 s** (−17.9 s on top of `ISS-4paf`; cumulative **244.0 s → 136.5 s**, −44.1 %)
  - User CPU: **172.3 s → 149.8 s** (−22.5 s)
  - Peak RSS: **750.6 MiB → 708.9 MiB** (−41.7 MiB)
  - On-disk size: **216 MiB** (unchanged)
- **Verification:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed` (ratcheted `HISTORY_REFS` from 3355 to 3353), `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `scripts/records.py check`, `cargo nextest run --workspace --profile ci` (1530/1530 passed) plus targeted re-run of `rizzdb-core`, `rizzdb-index`, `rizzdb-lsm`, and `rizzdb-demo-shop` after adding escaped-string flat scanner support. New test: `json_for_each_scalar_matches_serde_json_across_edge_cases` (`rizzdb-core`).
