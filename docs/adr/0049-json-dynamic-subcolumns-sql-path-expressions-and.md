# ADR-0049 — JSON dynamic subcolumns, SQL path expressions, and JSON path indexing

- **Status:** accepted
- **Created:** 2026-12-07
- **Amends:** [ADR-0008](0008-bitmap-index-candidate-superset.md), [ADR-0010](0010-scalar-data-types.md), [ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md), [ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md), [ADR-0046](0046-persistent-full-text-indexes-and-lazy-disk.md)
- **Amended by:** [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md), [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md), [ADR-0074](0074-correlated-subqueries-run-from-their-one-bound.md), [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0129](0129-native-jsonb-path-level-planner-statistics-and.md)

## Context

RizzDB stores validated, canonicalized `DataType::Json` columns ([ADR-0010](0010-scalar-data-types.md)), compressed per chunk with `DICT`/`FSST`/`DICT_FSST` ([ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md)). However:

1. SQL has no JSON path operators (`->`, `->>`, dot-path `col.key`), typed JSON accessors (`JSON_TEXT`, `JSON_INT`, `JSON_FLOAT`, `JSON_BOOL`, `JSON_EXTRACT`), or `CAST(expr AS TYPE)`. Queries cannot filter, group, sort, or aggregate over keys inside a `JSON` column.
2. In column-primary tables (`WITH (storage = 'column')`), every `JSON` column is stored as opaque text blobs without per-key subcolumns or zone maps: reading one attribute requires decoding and parsing the entire JSON document per row.
3. Secondary indexes (`BITMAP`, `FULLTEXT`) and disjunctive `Database::facets` ([ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md), [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md)) reject `DataType::Json` columns, forcing applications with heterogeneous per-category or semi-structured attributes (e.g. e-commerce product specs, OTel span attributes, event payloads) into generic slotted columns (`attr_s1..attr_s6`, `attr_n1..attr_n2`, `attr_b1..attr_b3`) or separate EAV tables.

## Decision

RizzDB adds end-to-end semi-structured JSON support across four cooperating layers, with zero schema-specific or workload-specific special cases:

### 1. SQL JSON path extraction, typed accessors, and `CAST`

- **Path syntax & operators:**
  - `expr -> 'key'` extracts child `'key'` from a `Json` object as `DataType::Json` (`NULL` if missing, non-object, or input is `NULL`; JSON `null` returns `Json("null")` as in PostgreSQL).
  - `expr ->> 'key'` extracts child `'key'` as `DataType::Text` (`NULL` if missing, non-object, JSON `null`, or input is `NULL`; JSON strings are unquoted, numbers/booleans/objects/arrays are formatted as compact text).
  - `JSON_EXTRACT(expr, 'a.b')` extracts nested dot-path `'a.b'` as `DataType::Json`.
  - Typed accessors `JSON_TEXT(expr, 'path')` (`Text`), `JSON_INT(expr, 'path')` (`Int64`), `JSON_FLOAT(expr, 'path')` (`Float64`), and `JSON_BOOL(expr, 'path')` (`Bool`) return typed SQL values directly (returning `NULL` on missing path, JSON `null`, or incompatible JSON value kind — matching typed subcolumn semantics while preserving [ADR-0010](0010-scalar-data-types.md) static typing).
  - `CAST(expr AS TYPE)` and PostgreSQL `expr::TYPE` cast between `Text`, `Int64`, `Float64`, `Bool`, and `Json` (strict parsing; `NULL` propagates `NULL`).
  - Dot-path column sugar `col.key` (or `alias.col.key`) resolves to `JSON_TEXT(col, 'key')` when `col` is a live `DataType::Json` column in scope and no table/alias matches `col`.
- Every JSON path expression is a first-class scalar expression usable in `SELECT`, `WHERE`, `GROUP BY`, `ORDER BY`, `HAVING`, `JOIN ON`, and aggregate arguments (`SUM`, `AVG`, `MIN`, `MAX`, `COUNT`).

### 2. Column-primary dynamic JSON subcolumns (`Encoding::JsonShredded`, byte 9)

- In column-primary row groups ([ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md) run format 2), a `DataType::Json` slot with `q > 0` non-NULL values may be encoded with **`Encoding::JsonShredded` (byte 9)**:
  - At flush/compaction time, the encoder scans the `q` JSON objects in the row group, flattens nested objects up to depth 8 (skipping keys containing `.` or NUL), and selects up to `MAX_SHREDDED_PATHS = 128` paths (ordered by frequency descending, then path ascending) whose non-null values share a single scalar type (`Int64`, `Float64`, `Bool`, or `Text`).
  - Each selected path is stored as a standard nested `ValueChunk` (inheriting `FOR`, `RLE`, `DICT`, `DICT_FSST`, `FSST`, `BOOL`, `FLOAT`, `PLAIN`, its own validity bitmap, and its own CRC32C) together with its `Zone` (`min`, `max`, `nulls`) in the chunk's sorted subcolumn directory.
  - All remaining data (explicit JSON `null` values, mixed-type paths, arrays, non-object JSON roots, paths beyond the 128-path cap, and keys containing `.`) is stored in a minimal `residual` `ValueChunk` (`Text`, `FSST`/`DICT_FSST`/`PLAIN`, omitted with `residual_len = 0` when empty for every row).
  - **Lossless canonical round-trip invariant:** reconstructing any row from `(shredded subcolumns + residual)` yields byte-for-byte identical canonical JSON (`Json::parse`) for every valid JSON value.
  - **Subcolumn scan pushdown:** when `LsmColumnScan` projects or filters a typed JSON path (`JSON_TEXT`/`JSON_INT`/`JSON_FLOAT`/`JSON_BOOL`/`->>`), it binary-searches the subcolumn directory, prunes whole groups via the subcolumn's `Zone` (or returns all-NULL in O(1) when the path is absent and `residual_len == 0`), and decodes only that subcolumn without parsing JSON.

### 3. Dynamic JSON path bitmap & full-text indexing

- **Full-text (`IndexKind::Fulltext`):** accepts `DataType::Json` columns alongside `DataType::Text`, indexing all string leaf values of the JSON document into the inverted posting lists.
- **JSON path bitmap (`CREATE INDEX name ON table USING BITMAP (json_col)`):**
  - When a single-column `BITMAP` index targets a `DataType::Json` column, it maintains an MVCC-safe dynamic JSON path roaring-bitmap index (`IndexKind::JsonBitmap`) mapping `(path, typed_scalar_value) -> RoaringBitmap<RowId>` with a bounded path/value cardinality cap and dirty-set rechecks at read time ([ADR-0008](0008-bitmap-index-candidate-superset.md) superset discipline), persisted atomically as a CRC32C-checked `.jbm` file on checkpoint and rebuilt if missing/corrupt.
  - Existing scalar `IndexKind::Bitmap` positions ([ADR-0008](0008-bitmap-index-candidate-superset.md), [ADR-0031](0031-bitmap-dirty-only-on-change.md), [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md)) keep their 1-code-per-row invariant unchanged.
  - `Database::facets` (`FacetQuery`) and the SQL planner push JSON path equality, `IN`, and numeric range filters as well as disjunctive JSON path facet counts directly onto the JSON bitmap index (`FacetPath::Bitmap`), seamlessly intersecting with regular bitmap and ordered indexes.

## Alternatives considered

- **Slotted generic columns (`attr_s1..6`, `attr_n1..2`, `attr_b1..3`):** pushes schema mapping into application code, caps attributes per category, breaks ad-hoc SQL readability, and does not generalize to arbitrary semi-structured data (OTel attributes, event logs).
- **Explicit functional indexes per path (`CREATE INDEX ON t (col->>'k')`):** requires knowing every JSON key at DDL time and creating dozens of indexes on heterogeneous catalogs.
- **Unshredded JSONB binary format only:** speeds up single-row extraction slightly but still reads and scans every key of every row during columnar analytics, losing dictionary/FOR/RLE compression and zone-map pruning.

## Consequences

- **Easier:** Semi-structured workloads (e-commerce catalogs, OTel spans/logs, event payloads, multi-tenant custom fields) store clean `JSON` documents with real semantic keys while retaining native columnar compression, zone-map pruning, roaring-bitmap disjunctive facets, and full-text search.
- **Harder:** `Encoding::JsonShredded` adds a nested chunk decoder and lossless canonical reconstruction path that must be tested across compaction, crash recovery, and corruption injection; JSON bitmap indexes require bounded cardinality guards and MVCC dirty-set rechecks.
- **Follow-up / revisit:** Array element indexing (`col @> ...` / GIN-style array containment) and explicit `ORDERED` expression indexes over high-cardinality JSON paths remain future extensions if needed.

## Amendments

### 2026-12-09 — [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md)

Assigns `RZJBM\0\0\x01` magic headers to JSON path bitmap index files.

### 2026-12-14 — [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md)

Enforces `MAX_DECOMPRESSED_BYTES` via `BoundedDecodeSink` during `JsonShredded` subcolumn decoding and JSON reconstruction.

### 2026-12-14 — [ADR-0074](0074-correlated-subqueries-run-from-their-one-bound.md)

Resolves `col.key` JSON dot-path sugar directly inside `SqlBinder` at every query and subquery nesting depth.

### 2026-12-15 — [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md)

Integrates `JsonBitmapScan` and `JsonShredded` column-scan pushdowns into `rizzdb-exec`'s unified optimizer.

### 2026-12-15 — [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)

Replaces `.jbm` sidecar files with manifest-registered `JsonBitmap` `.seg` base and signed-delta segments.

### 2026-12-23 — [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md)

Consolidates `JsonBitmap` `.seg` store orchestration, retryable online builds, and `ENOSPC` recovery fallback into `SegmentedIndexStore`.

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Replaces `serde_json` DOM parsing across JSON path extraction and `JsonShredded` with streaming extractors and `TrackedVec`-backed `JsonTape`.

### 2026-12-30 — [ADR-0129](0129-native-jsonb-path-level-planner-statistics-and.md)

Adds `ANALYZE`-collected `JsonbPathStats` (selectivity, MCV, `ndistinct`, histograms, `untracked_frac`) for JSONB predicates.
