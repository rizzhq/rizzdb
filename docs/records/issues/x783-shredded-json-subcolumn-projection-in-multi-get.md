---
id: IS-x783
title: "Shredded JSON subcolumn projection in multi_get and bitmap_scan"
status: done
priority: P1
depends: []
created: 2026-12-24
closed: 2026-12-25
---

# IS-x783 — Shredded JSON subcolumn projection in multi_get and bitmap_scan

## Goal

`TableColumnsScan` (`crates/rizzdb-lsm/src/colscan/group.rs`) already pushes down typed JSON path projections (`JsonPathProj`) to `ValueChunk::gather_json_subcolumn`, reading only the matching shredded subcolumns without reconstructing full JSON documents. However, `multi_get` (`rizzdb_lsm::multi_point_read_columns`), `Txn::try_bitmap_scan`, `Txn::fetch_rows_columns`, and non-scan `SelectPlan` paths (`Read::Bitmap`, `Read::Rows`, `LateMaterializeIter`, `fts::open`) still fetched whole JSON columns (`&t.fetch`) and ran `project_json` in memory — forcing a `+40` column-cost penalty in `TableSource::target` to steer the planner away from `BitmapScan`/`JsonBitmap` on shredded JSON queries.

Push `JsonPathProj` directly into `multi_point_read_columns_with_json`, `TableReader::multi_get_columns_with_json`, `Txn::fetch_rows_columns_with_json`, `Txn::try_bitmap_scan_with_json`, and `SelectPlan`, then retire the `+40` unshredded JSON reconstruction penalty in `TableSource::target`.

## References

- `refs/duckdb/src/storage/table/variant_column_data.cpp` (`PushdownShreddedFieldExtract`) and `refs/duckdb/src/storage/table/variant/variant_shredding.cpp`: pushing projected variant/JSON field extracts down to individual shredded subcolumns instead of reconstructing the full variant value.
- `refs/clickhouse/src/Columns/ColumnObject.h` and `refs/clickhouse/src/Storages/MergeTree/MergeTreeRangeReader.cpp`: reading only requested typed subcolumns during selective range/row-ID reads.

## Behavior

- `rizzdb_lsm::multi_point_read_columns_with_json` accepts `json_projs: &[(usize, JsonPathProj)]` alongside regular `slots`/`types`:
  - Deduplicates slot `ChunkId`s across regular `slots` and `json_projs` so multiple path extracts from one JSON column read the column chunk once per touched group.
  - On dense column groups, invokes `ValueChunk::gather_json_subcolumn(&jp.path, jp.target_type, positions, out)` directly into the trailing output columns.
  - On memtable hits, non-dense/unclean groups, older-schema groups, and entries-format runs, returns the raw row in `ColumnFetch::read` so `LsmAuthority::columns_in_with_json` resolves blobs and evaluates `jp.eval(&v)`.
- `TableReader::multi_get_columns_with_json` provides a default fallback over `multi_get` + `JsonPathProj::eval`, overridden by `LsmAuthority` using `columns_in_with_json`.
- `Txn::fetch_rows_columns_with_json` and `Txn::try_bitmap_scan_with_json` fetch committed rows with shredded `json_projs` and evaluate `json_projs` over uncommitted own writes in `merge_batch_with_json`.
- `Storage::rows_by_id_with_json` and `Storage::bitmap_scan_with_json` expose this to `rizzdb-exec`; `SelectPlan::read`, `LateMaterializeIter`, and `fts::open` use them directly when `!t.scan.projs.is_empty()`, and `TableSource::target` retires the `+40` unshredded JSON penalty.

## Tests

- `crates/rizzdb-query/tests/fast/sql/ordered_index.rs::shredded_json_multi_get_and_bitmap_scan_parity`: verifies `Txn::fetch_rows_columns_with_json`, `BitmapScan`, `JsonBitmap` (`Read::Rows`), and `FTS` queries projecting 5 shredded/residual/missing `JSON_TEXT`/`JSON_INT`/`JSON_FLOAT`/`JSON_BOOL` paths across flushed column groups, memtable rows, `NULL` JSON values, and uncommitted own writes (`INSERT`, `UPDATE`, `DELETE`) on both `Row` and `Column` storage.

## Outcome

Pushed `JsonPathProj` down into `rizzdb_lsm::multi_point_read_columns_with_json` (`ValueChunk::gather_json_subcolumn` on dense column groups with deduplicated slot `ChunkId`s), `TableReader::multi_get_columns_with_json` / `LsmAuthority::columns_in_with_json`, `Txn::fetch_rows_columns_with_json`, `Txn::try_bitmap_scan_with_json`, `Storage::{rows_by_id_with_json, bitmap_scan_with_json}`, `CatalogStorage`, and `SelectPlan` (`Read::Bitmap`, `Read::Rows`, `Read::Stop` fallback, `LateMaterializeIter`, and `fts::open`), and retired the `+40` unshredded JSON reconstruction penalty in `TableSource::target` while accounting for `scan.projs.len()` in `TableSource::projected_cols`. Verified with `scripts/check-closeout.py --pre-push`.

