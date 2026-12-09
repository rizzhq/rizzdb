---
id: ISS-0168
title: "Add column-primary dynamic JSON subcolumns (JsonShredded) and subcolumn pushdown"
status: done
priority: P1
depends: [ISS-0167]
created: 2026-12-07
closed: 2026-12-07
adrs: [ADR-0049]
---

# ISS-0168 — Add column-primary dynamic JSON subcolumns (JsonShredded) and subcolumn pushdown

## Goal

Column-primary runs (`ADR-0034`) currently store `DataType::Json` columns as opaque text blobs (`Plain`, `Dict`, `Fsst`, `DictFsst`). Analytical queries that filter, group, or aggregate on JSON paths must decode and parse full JSON documents for every row and cannot zone-prune row groups on JSON fields.

This issue implements layer 2 of `ADR-0049`: dynamic JSON subcolumn shredding inside `Encoding::JsonShredded` (byte 9) and subcolumn projection + filter pushdown with per-subcolumn zone pruning across `rizzdb-core`, `rizzdb-lsm`, `rizzdb-txn`, and `rizzdb-query`.

## Behavior

1. **Lossless JSON shredding & reconstruction (`crates/rizzdb-core/src/json.rs`):**
   - `shred_json_batch` analyzes a group's non-NULL JSON documents and selects up to `MAX_SHREDDED_PATHS = 128` uniform scalar paths (`Int64`, `Float64`, `Bool`, `Text`, up to `MAX_JSON_FLATTEN_DEPTH = 8`, path length `<= 256`, no `.` or `\0` in keys, no parent/child or multi-type conflicts, exact float round-trip check).
   - Unshreddable values (explicit JSON `null`, mixed-type keys, arrays, non-object roots, empty nested objects `{}`, `-0.0`, huge non-roundtripping numbers, overflow paths) stay in a minimal lossless `residual` `DataType::Json` column (`None` when empty across the group).
   - `reconstruct_json_row` / `reconstruct_json_batch` reconstruct the exact byte-for-byte canonical sorted-key `Json` document.
   - `JsonPathFilter` and `JsonPathProj` represent pushed-down typed JSON path predicates and subcolumn projections.

2. **`Encoding::JsonShredded` (byte 9) in `rizzdb-lsm` (`crates/rizzdb-lsm/src/encoding.rs`):**
   - Admitted for `PhysicalType::Json` when `q > 0`; competes in `encode_slot` by smallest encoded byte length (tie-break rank 1).
   - Stores a sorted subcolumn directory (`path`, `type_tag`, `Zone`, nested standard `ValueChunk` inheriting `FOR`/`RLE`/`DICT`/`DICT_FSST`/`FSST`/`BOOL`/`FLOAT`) plus an optional nested `residual` `ValueChunk` (`DataType::Json`, `residual_len = 0` when absent, never recursively shredded).
   - Full structural + per-value + G13 subcolumn zone verification (`ValueChunk::structural`, `ValueChunk::full`, `ValueChunk::full_zoned`, `FusedCheck`), accurate `extra_heap_bytes` accounting, O(1) random access (`get`), range decode (`decode_range`), and direct subcolumn fast paths (`json_subcolumn_may_match`, `decode_json_subcolumn`, `gather_json_subcolumn`, `select_json_subcolumn`).
   - Dated amendment added to `ADR-0034` documenting `Encoding::JsonShredded` (byte 9).

3. **Subcolumn pushdown & zone pruning (`colscan`, `rizzdb-txn`, `rizzdb-query`):**
   - `LsmColumnScan` and `MergeAllScan` accept `json_filters` and `json_projs`, pruning whole row groups on per-subcolumn `Zone` maps (and skipping groups immediately when a path is absent and `residual` is empty), evaluating typed subcolumn filters directly on the shredded subcolumn without JSON parsing, and projecting typed subcolumns without reconstructing full JSON.
   - `Txn::table_columns_json` and `Reader::table_columns_json` wire the scan through the MVCC uncommitted overlay (`columnar.rs`).
   - `rizzdb-query`'s expression scan and aggregate paths push single-table JSON path filters and subcolumn projections onto `Reader::table_columns_json` whenever a table-columns scan is used.

## Tests

- `rizzdb-core` unit and `proptest` round-trip tests proving lossless canonical JSON shredding/reconstruction across arbitrary nested documents, mixed types, explicit `null`, arrays, empty objects, non-object roots, dotted keys, `-0.0`, and >128 paths.
- `rizzdb-lsm` encoding tests: `JsonShredded` round-trip, `FusedCheck` folding, `extra_heap_bytes` / block cache accounting, planted corruption violations (G6, G12, G13, G14), direct subcolumn decode/gather/select, and zone pruning.
- `rizzdb-txn` / `colscan` tests comparing `LsmColumnScan` vs `MergeAllScan` with `json_filters` and `json_projs` across memtables, flushed `JsonShredded` runs, compaction, crash/reopen, and uncommitted overlays.
- `rizzdb-query` SQL tests verifying exact results across `row` and `column` storage plus `EXPLAIN ANALYZE` confirming subcolumn projection and group pruning on `JsonShredded` runs.

## Outcome

Implemented layer 2 of `ADR-0049` and amended `ADR-0034`:
- Added lossless JSON shredding & reconstruction (`shred_json_batch`, `reconstruct_json_row`, `coerce_shredded_scalar`, `json_extract_typed`, `JsonPathFilter`, `JsonPathProj`) in `crates/rizzdb-core/src/json.rs` with unit and `proptest` byte-exact round-trip verification.
- Added `Encoding::JsonShredded` (byte 9) in `crates/rizzdb-lsm/src/encoding.rs` with up to 128 typed subcolumns (`Int64`, `Float64`, `Bool`, `Text` inheriting `FOR`/`RLE`/`DICT`/`DICT_FSST`/`FSST`/`BOOL`/`FLOAT` and G13 `Zone` maps), optional lossless `residual` chunk, full/structural/`FusedCheck` verification, accurate `extra_heap_bytes` cache accounting, and direct subcolumn fast paths (`json_subcolumn_may_match`, `decode_json_subcolumn`, `gather_json_subcolumn`, `select_json_subcolumn`, `select_json_subcolumn_candidates`).
- Wired `json_filters` and `json_projs` through `LsmColumnScan`, `TableReader::scan_with_json`, `BatchStream`, `Txn::table_columns_json`, `Reader::table_columns_json`, and `crates/rizzdb-query/src/sql/json_pushdown.rs` (streaming single-table JSON scans and grouped aggregates directly over shredded subcolumns without full JSON reconstruction when no index scan is preferred).
- Verified with `rizzdb-core` JSON proptests, `rizzdb-lsm` encoding/fused_check/block_charge tests, `rizzdb-txn` colscan tests, `json_shredded_subcolumn_pushdown_zone_pruning_and_overlay` (row + column + reopen + overlay), `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, and `scripts/records.py check`.

