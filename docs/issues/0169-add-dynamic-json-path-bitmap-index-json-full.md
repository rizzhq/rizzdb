---
id: ISS-0169
title: "Add dynamic JSON path bitmap index, JSON full-text indexing, and disjunctive JSON facets"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
adrs: [ADR-0049]
---

# ISS-0169 — Add dynamic JSON path bitmap index, JSON full-text indexing, and disjunctive JSON facets

## Goal

`ADR-0049` establishes end-to-end semi-structured JSON support in RizzDB. After `ISS-0167` (SQL JSON path expressions, typed accessors, and `CAST`) and `ISS-0168` (`Encoding::JsonShredded` column-primary dynamic subcolumns with zone-map pruning), secondary indexing and native disjunctive faceting still reject `DataType::Json` columns:

1. `IndexKind::Fulltext` only accepts `DataType::Text` columns, so applications cannot full-text search leaf string values stored inside a `JSON` column without duplicating them into a denormalized text column.
2. `CREATE INDEX name ON table USING BITMAP (json_col)` fails because `IndexKind::Bitmap` requires scalar index types (`ADR-0008`), preventing roaring-bitmap indexing over dynamic JSON keys.
3. `FacetQuery` (`Database::facets`, `Database::facet_rows`) and the SQL planner have no JSON path selections, disjunctive JSON path facet counts, JSON path range filters, or `JsonBitmap` index pushdown.

When this issue closes:
- `IndexKind::Fulltext` accepts `DataType::Json` columns alongside `DataType::Text` and indexes all JSON leaf string values across `INSERT`/`UPDATE`/`PATCH`/`DELETE` and reload.
- `IndexKind::JsonBitmap` (created via `CREATE INDEX name ON table USING BITMAP (json_col)` or `Engine::create_json_bitmap_index`) maintains an MVCC-exact, bounded-cardinality, CRC32C-checked dynamic `(path, typed_scalar) -> RoaringBitmap` index persisted atomically on `CREATE INDEX`, `checkpoint()`, and `close()`, and reloaded (or rebuilt if stale/missing/corrupted) on `Engine::open()`.
- `FacetQuery` supports `select_json`, `count_json`, and `filter_json_range`, executing identically across `FacetPath::Bitmap`, `FacetPath::Fetch`, and `FacetPath::Scan` (as well as `facet_rows`) with MVCC snapshot isolation and read-your-own-writes exactness.
- The single-table SQL planner pushes selective JSON path predicates onto a live `IndexKind::JsonBitmap` (`JsonBitmapScan`) while keeping wide analytical queries on `TableColumnsScan` (`Encoding::JsonShredded`).
- `ADR-0049` is updated to `status: accepted`.

## Behavior

- **Full-text on JSON (`IndexKind::Fulltext`):**
  - `IndexDef::validate` admits `DataType::Text | DataType::Json`.
  - `extract_title_body` flattens `Value::Json` via `json_flatten_scalars(..., MAX_JSON_FLATTEN_DEPTH)` and indexes all `Value::Text` leaf values (space-separated).
- **Dynamic JSON path bitmap index (`IndexKind::JsonBitmap`):**
  - Catalog codec tag `5`: `column: u16`.
  - `JsonBitmapIndex` (`crates/rizzdb-index/src/json_bitmap.rs`) maintains per-path `BTreeMap<Value, RoaringBitmap>`, `live_docs`, and overflow doc bitmaps (`MAX_JSON_BITMAP_PATHS = 256`, `MAX_JSON_BITMAP_VALUES_PER_PATH = 65_536`, `MAX_JSON_BITMAP_PATH_LEN = 256`) so high-cardinality paths degrade safely to row rechecks without missing rows.
  - Binary persistence format `RJBM` v1 (`jbm-{id:08}.jbm`) includes `persisted_ts` and a trailing CRC32C; the decoder is total and rejects truncated, trailing-byte, or corrupted files, triggering an automatic rebuild on open.
  - `LiveJsonBitmap` (`crates/rizzdb-txn/src/json_bitmap.rs`) records recent committed `doc_id`s per `commit_ts` so reads at any covered `snapshot.read_ts` recheck only rows modified after `read_ts`, uncommitted own writes, and overflow docs (zero rechecks on clean latest snapshots).
  - `DROP INDEX` and `DROP TABLE` clean up live state and remove `jbm-{id:08}.jbm`.
- **Disjunctive JSON facets & `facet_rows`:**
  - `FacetQuery::select_json(col, path, values)`, `FacetQuery::count_json(col, path)`, `FacetQuery::filter_json_range(col, path, target_type, lower, upper)`.
  - `FacetCounts::json_columns: Vec<Vec<(Value, usize)>>` returns per-path `(Value, count)` pairs in sorted `Value` order, excluding zero counts.
  - On `FacetPath::Bitmap`, scalar facet counts are restricted by exact JSON selections/ranges, and each JSON path count intersects the exact scalar base set with all JSON ranges and all *other* JSON selections (disjunctive).
  - On `FacetPath::Fetch` and `FacetPath::Scan`, `Counter::fold` and `plan_select` evaluate JSON ranges, selections, and counts directly from the `DataType::Json` column.
- **SQL `JsonBitmapScan` pushdown:**
  - Single-table queries with pushable `JsonPathFilter` conjuncts on a column with a live `IndexKind::JsonBitmap` use `JsonBitmapScan` when the candidate set is selective (`choose_bitmap_vs_scan`), fetching only matching rows at the snapshot and reporting `JsonBitmapScan <index_name>` in `EXPLAIN ANALYZE`.

## Tests

- `rizzdb-index`: unit tests for `JsonBitmapIndex` insert/update/delete, equality/IN/range queries, typed coercion, cardinality overflow safety, and `RJBM` encode/decode round-trip + corruption rejection.
- `rizzdb-log`: codec round-trip test for `IndexKind::JsonBitmap`.
- `rizzdb-txn`: `IndexKind::Fulltext` on `DataType::Json` (insert/update/patch/delete/reopen); `IndexKind::JsonBitmap` lifecycle (`CREATE`, `INSERT`/`UPDATE`/`PATCH`/`DELETE`, `checkpoint` + reopen fast path, corrupt `.jbm` rebuild, `DROP INDEX`, MVCC snapshot isolation + uncommitted write overlay).
- `rizzdb-query`: differential test verifying `FacetPath::Bitmap`, `FacetPath::Fetch`, and `FacetPath::Scan` (plus `facet_rows`) return identical counts and rows across scalar + JSON selections, ranges, FTS, updates, deletes, and uncommitted writes; SQL `CREATE INDEX ... USING BITMAP (json_col)` + `JsonBitmapScan` vs `TableColumnsScan` verification in `EXPLAIN ANALYZE`.

## Outcome

- Enabled `DataType::Json` columns in `IndexKind::Fulltext` (`rizzdb-core::schema`, `rizzdb-txn::fts`), flattening JSON leaf string values up to `MAX_JSON_FLATTEN_DEPTH` on `INSERT`/`UPDATE`/`PATCH`/`DELETE` and reload.
- Added `IndexKind::JsonBitmap` (log codec tag `5`), bounded-cardinality `JsonBitmapIndex` with CRC32C-checked `RJBM` v1 binary persistence (`crates/rizzdb-index/src/json_bitmap.rs`), and engine-managed MVCC-exact `JsonBitmapStore` (`crates/rizzdb-txn/src/json_bitmap.rs`) with automatic reload, corruption rebuild, checkpoint/close persistence, and `DROP INDEX`/`DROP TABLE` cleanup.
- Extended `FacetQuery` (`select_json`, `count_json`, `filter_json_range`), `FacetCounts::json_columns`, `facets`, and `facet_rows` across `FacetPath::Bitmap`, `FacetPath::Fetch`, and `FacetPath::Scan`, plus single-table SQL `JsonBitmapScan` pushdown for selective JSON predicates (`crates/rizzdb-query/src/{facets.rs, sql/json_pushdown.rs}`).
- Accepted `ADR-0049`. Verified with `cargo fmt`, `clippy --all-targets`, `clippy --lib --bins`, `check-disallowed`, `cargo doc --no-deps`, `records.py check`, and 607/607 passing tests across `rizzdb-core`, `rizzdb-log`, `rizzdb-index`, and `rizzdb-query`.

