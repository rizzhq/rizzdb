---
id: ISS-e696
title: "Build JsonBitmapIndex and FtsIndex directly from JsonShredded subcolumns and dictionaries"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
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

## Outcome

- **Direct `JsonShredded` & dictionary-preserving chunk decoding (`crates/rizzdb-lsm/src/encoding.rs`):**
  - Exposed `ShreddedSubcolRef<'a>`, `ValueChunk::has_nulls`, `ValueChunk::shredded_parts` (returning typed subcolumn views and optional residual chunk without reconstructing JSON strings), and `ValueChunk::decode_all_column` (preserving `ColumnVec::Dict` for dictionary-encoded text chunks).
- **Clean format-2 column run discovery (`crates/rizzdb-txn/src/lsm/read.rs`, `crates/rizzdb-txn/src/table.rs`):**
  - Added `LsmAuthority::clean_column_runs_at` (and `LsmStorage` forwarder) plus `clean_group_doc_ids` (zero-I/O range generation for dense groups, `PackedU64::to_vec` for sparse groups), falling back seamlessly to general `TableReader::scan` whenever memtables, overlapping runs, or non-clean groups exist.
- **Direct shredded & dictionary-code `JsonBitmapIndex` bulk build (`crates/rizzdb-index/src/json_bitmap.rs`, `crates/rizzdb-txn/src/json_bitmap.rs`):**
  - Added `JsonBitmapIndex::{add_live_docs, insert_shredded_column, insert_residual_json}`: for `ColumnVec::Dict` subcolumns, accumulates `doc_id`s into per-code `RoaringBitmap`s via O(1) `push` with zero per-row string/map lookups and unions once per dictionary entry; handles `Bool`, `Int64`, `Float64`, `Text`, residuals, NULLs, and overflow caps identically to `insert_doc_json`.
  - Updated `build_json_bitmap_from_table` to stream clean `JsonShredded` subcolumns directly (and read `ColumnVec::Json` zero-copy on the general fallback path).
- **Direct shredded & dictionary-cached `FtsBulkBuilder` (`crates/rizzdb-index/src/fts.rs`, `crates/rizzdb-txn/src/fts.rs`):**
  - Added streaming term-interning API on `FtsBulkBuilder` (`begin_doc`, `intern_text_into`, `add_interned_terms`, `add_text_field`, `finish_doc`).
  - Updated `build_fts_builder_from_table` to read only `DataType::Text` subcolumns of clean `JsonShredded` chunks (skipping all non-text JSON subcolumns and all JSON string reconstruction) and cache tokenized/interned `term_id`s per dictionary code (`DictTerms`) across `ColumnVec::Dict` text columns and shredded text subcolumns.
- **Measured 1M seed (`rizzdb-demo-shop --scale 1m --seed-only`, `--release`, 2-vCPU VM):**
  - Wall time: **54.1 s → 40.7 s** (−13.5 s / −24.9 % on top of `ISS-tnbh`; cumulative **244.0 s → 40.7 s**, **6.00× faster**, now faster than SQLite's 47.7 s even with 1M JSON-path bitmap + 1M FTS + 26 secondary indexes)
  - User CPU: **61.6 s → 43.6 s** (cumulative **267.5 s → 43.6 s**, −83.7 %)
  - Peak RSS: **324.3 MiB → 286.2 MiB** (cumulative **812.0 MiB → 286.2 MiB**, −64.8 %)
  - On-disk size: **214 MiB** (`fts-00000008.fts` 62 MiB, `jbm-00000001.jbm` 21 MiB — byte-identical format)
- **Verification:** `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `scripts/records.py check`, `cargo test --doc --workspace`, `cargo nextest run --workspace --profile ci` (1534/1534 passed). New/extended tests: `shredded_column_build_matches_insert_doc_json` (`rizzdb-index`), streaming/interning parity in `bulk_builder_produces_byte_identical_v3_and_search_results` (`rizzdb-index`).


