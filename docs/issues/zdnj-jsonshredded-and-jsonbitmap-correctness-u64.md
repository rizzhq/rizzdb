---
id: ISS-zdnj
title: "JsonShredded and JsonBitmap correctness: u64 precision, nested parent paths, float-text parity, and overflow tracking"
status: done
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-xre9
created: 2026-12-09
closed: 2026-12-09
---

# ISS-zdnj — JsonShredded and JsonBitmap correctness: u64 precision, nested parent paths, float-text parity, and overflow tracking

## Goal

Fix all four reproduced P0 `JsonShredded` and `JsonBitmapIndex` correctness defects reported by
Fable ([finding B2](../reviews/2026-12-09-fable.md)) and Carbon
([findings D1–D3](../reviews/2026-12-09-carbon.md)), which violate Invariants 1, 3, and 5:

1. **Silent `u64 > i64::MAX` corruption in `scan_flat_canonical_object` (Carbon D1):**
   `crates/rizzdb-core/src/json.rs` falls from `parse::<i64>()` straight into `parse::<f64>()`
   without checking lossless decimal round-trip, permanently corrupting 64-bit unsigned integers
   such as `10000000000000000001` into `1e+19` on column-primary tables. Keep non-lossless numbers
   in `residual` just as `json_shreddable_scalar` does.
2. **Nested parent object paths return `NULL` and false zone-map prunes (Carbon D2):**
   `crates/rizzdb-lsm/src/encoding/json_shred.rs` (`json_subcolumn_may_match`,
   `decode_json_subcolumn`, `gather_json_subcolumn`) looks up only exact leaf paths in `subcols`,
   returning `NULL` (or truncated objects) and skipping matching chunks for parent paths such as
   `JSON_EXTRACT(doc, '$.gpu')` / `JSON_TEXT(doc, '$.gpu')`, and omits `DataType::Json` in
   `json_subcolumn_may_match`. Reconstruct child subcolumns prefixed with `"path."` (or fall back
   to full JSON decode and disable pruning for non-leaf paths) and handle `DataType::Json`
   correctly.
3. **JSON float-to-text formatting divergence across physical representations (Fable B2 / Carbon D3):**
   `coerce_shredded_scalar` formats `Float64(10.0)` with `f64::to_string()` (`"10"`) while
   unshredded `json_extract_text` uses `serde_json::Number::to_string()` (`"10.0"`), so
   `JSON_TEXT(doc, '$.price') = '10.0'` changes from 10,000 rows to 0 after flush/compaction or
   `CREATE INDEX ... USING BITMAP (doc)`. Unify float-to-text rendering across memtable,
   `JsonShredded`, and `JsonBitmapIndex`.
4. **Candidate-superset violation for unindexed JSON values in `JsonBitmapIndex` (Carbon D3):**
   `json_for_each_scalar` skips `-0.0`, arrays, objects, and paths deeper than
   `MAX_JSON_FLATTEN_DEPTH = 8` without recording the document in `overflow_path_docs`, while
   `json_pushdown.rs` strips the residual filter — producing silent false negatives immediately
   after creating a JSON bitmap index. Record such documents in `overflow_path_docs` (and/or
   enforce candidate-superset recheck) so indexed and unindexed queries always agree.

When this closes: row-primary, column-primary (memtable + flushed + compacted), and JSON-bitmap
indexed queries return identical results for `u64 > i64::MAX`, nested parent objects, integer-like
floats (`10.0`), `-0.0`, JSON arrays/objects, and deep (`> 8`) paths, proven by fast-tier
regression tests across all three physical representations.

## Outcome

Fixed all four P0 `JsonShredded` and `JsonBitmapIndex` correctness defects:

- **`u64 > i64::MAX` lossless shredding (Carbon D1):** updated `scan_flat_canonical_object` and `for_each_indexable_rec` in `crates/rizzdb-core/src/json.rs` to require a decimal/exponent marker plus lossless `serde_json::Number::from_f64(v).to_string() == num_str` round-trip before shredding/indexing as `Float64`, keeping `u64 > i64::MAX` and other non-lossless numbers untouched in `residual`.
- **Nested parent object paths & `DataType::Json` pruning (Carbon D2):** added `has_child_subcol` (`partition_point` over `"{norm}."`) in `crates/rizzdb-lsm/src/encoding/json_shred.rs`, handled `DataType::Json` in `json_subcolumn_may_match`, and fell back to full canonical JSON reconstruction in `decode_json_subcolumn` and `gather_json_subcolumn` whenever a requested path is a parent of shredded child subcolumns.
- **Float-to-text formatting parity (Fable B2 / Carbon D3):** unified `coerce_shredded_scalar` `(Value::Float64, DataType::Text)` in `crates/rizzdb-core/src/json.rs` to format via `serde_json::Number::from_f64` (`"10.0"`), matching unshredded `json_extract_text` across memtable, `JsonShredded`, and `JsonBitmapIndex`.
- **`JsonBitmapIndex` candidate-superset overflow tracking (Carbon D3):** added `json_for_each_indexable` / `JsonIndexEvent` in `crates/rizzdb-core/src/json.rs` and wired `JsonBitmapIndex` (`insert_doc_json`, `insert_residual_json`, `insert_shredded_column`) to record per-path unindexed values (`-0.0`, `u64 > i64::MAX`, arrays, nested/ancestor objects) in `PathBitmap::overflow_docs` and unrepresentable paths (depth `>= 8`, dotted/NUL/empty keys, non-object roots) in `overflow_path_docs`; updated `match_json_values_row` / `match_json_row_values` to recheck non-scalar values via `json_extract_typed`.
- **Verification:** added `json_shredded_and_bitmap_parity_u64_nested_float_text_and_overflow` testing row-primary, column-primary (memtable + flushed + pure-nested `residual = None`), and `JsonBitmap` (built from shredded runs + persisted/reopened); `scripts/check-closeout.py --changed` passed all 1,471 affected CI tests.
