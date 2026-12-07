---
id: ISS-0170
title: "Migrate demo shop products from attr_* columns to specs JSON column"
status: done
priority: P1
depends: [ISS-0167, ISS-0168, ISS-0169]
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0170 — Migrate demo shop products from attr_* columns to specs JSON column

## Goal

`rizzdb-demo-shop` previously modeled heterogeneous per-category product attributes across 8 store categories using 11 generic slotted columns (`attr_s1..attr_s6`, `attr_n1..attr_n2`, `attr_b1..attr_b3`) because RizzDB lacked SQL JSON path expressions, column-primary dynamic JSON subcolumns, JSON full-text indexing, and dynamic JSON path bitmap facets.

Now that `ADR-0049` is complete (`ISS-0167`, `ISS-0168`, `ISS-0169`), replace those 11 slotted columns with a single semantic `specs JSON NOT NULL` column backed by RizzDB's native JSON capabilities:

- `products` schema drops `attr_s1..6`, `attr_n1..2`, `attr_b1..3` in favor of `specs JSON NOT NULL` storing real per-category semantic keys (e.g. `processor`, `ram`, `storage`, `display_panel`, `gpu`, `os`, `screen_size_in`, `weight_g`, `backlit_keyboard`, `touchscreen`, `thunderbolt4` for laptops; `form_factor`, `connectivity`, `audio_codec`, `battery_life_hrs`, `anc`, etc. for audio; and corresponding real keys for all 8 categories).
- `idx_products_facets` covers the 7 shared scalar columns (including banded `price_cents`), `idx_products_specs` (`USING BITMAP (specs)`) indexes all dynamic JSON paths, `idx_products_n1`/`idx_products_n2` are removed, and `idx_products_fts` indexes `(sku, name, brand, color, tags, specs)` natively.
- Storefront faceting (`Database::facets`), catalog pagination (`Database::facet_rows` / SQL JSON path queries), product detail rendering, SQL Workbench presets/schema, `scripts/demo-measure.py`, and `scripts/bench/cloudrun-job/bench.py` use `specs` and SQL JSON path expressions (`specs->>'processor'`, `specs->>'ram'`, `JSON_INT`, `JSON_BOOL`) with zero `attr_*` remnants.

## Behavior

- `rizzdb` facade exports `Json` and adds `NamedRow::get_json`.
- `crates/rizzdb-demo-shop/src/facets.rs` replaces `column: "attr_*"` with semantic JSON key `path: &'static str` on `TextFacetDef`, `NumFacetDef`, and `BoolFacetDef`, exposing `"path"` in `CategorySchema::to_json()`.
- `crates/rizzdb-demo-shop/src/seed.rs` creates `products` with `specs JSON NOT NULL`, seeds canonical JSON objects with semantic per-category keys, creates `idx_products_specs ON products USING BITMAP (specs)`, and includes `specs` in `idx_products_fts`.
- `crates/rizzdb-demo-shop/src/shop.rs` builds disjunctive JSON facets via `FacetQuery::select_json`, `count_json`, and `filter_json_range` (hitting `FacetPath::Bitmap` and `FTS+Bitmap`), pages filtered catalog listings using `Database::facet_rows` when JSON attribute filters are active (and SQL `ORDER BY ... LIMIT` otherwise), and parses `specs` JSON cleanly in `product_row_to_json`.
- `web/src/components/SqlWorkbench.tsx` updates `SCHEMA_TABLES` (`specs`) and adds a JSON subcolumn analytics preset (`Laptop Specs by CPU & RAM`), and `crates/rizzdb-demo-shop/assets/` is rebuilt.
- `scripts/demo-measure.py` and `scripts/bench/cloudrun-job/bench.py` update `products` queries/schema from `attr_s1`/`attr_s2` to `specs->>'processor'`/`specs->>'ram'`.

## Tests

- All `rizzdb-demo-shop` integration tests (`http_api`, `admin_lifecycle`, `otel_monitoring`) pass against the migrated `specs JSON NOT NULL` schema.
- `node --check crates/rizzdb-demo-shop/assets/app.js` and interactive headless Playwright + Chrome walkthrough with screenshot inspection verify storefront category/JSON facet filtering, JSON FTS search, product detail specs, SQL Workbench JSON preset, and admin product view with zero console/page/HTTP errors.
- Full closeout checks (`fmt`, `clippy`, `check-disallowed`, `cargo doc`, `records.py check`, `check-scripts.py`, `cargo nextest run --workspace --profile ci`, loom tests, differentials, `lsm-tiny`, `storage-column`, `check-bench-plain.py`).

## Outcome

Migrated `rizzdb-demo-shop` (`products`) and all associated tooling/UI from the 11 generic `attr_*` columns to a single semantic `specs JSON NOT NULL` column backed by RizzDB's `ADR-0049` JSON engine capabilities:

- **`rizzdb` facade (`crates/rizzdb/src/lib.rs`):** Re-exported `Json`, added `NamedRow::get_json`, and updated `Database::wait_indexes_ready` to treat synchronously built `IndexKind::JsonBitmap` indexes as immediately ready (matching `Fulltext`).
- **`rizzdb-txn` (`crates/rizzdb-txn/src/json_bitmap.rs`):** Avoided issuing a spurious `vfs.remove` when dropping non-`JsonBitmap` indexes (preserving deterministic VFS operation counts in crash-loop simulation tests).
- **`rizzdb-demo-shop` (`facets.rs`, `seed.rs`, `shop.rs`, `prefetch.rs`, `tests/http_api.rs`):**
  - Replaced `column: "attr_*"` with semantic JSON path keys (`path`) across all 88 category attributes in all 8 categories.
  - Updated `products` DDL to 13 columns with `specs JSON NOT NULL`, replaced `idx_products_n1`/`idx_products_n2` with `idx_products_specs ON products USING BITMAP (specs)`, shrunk `idx_products_facets` to the 7 shared scalar columns + price bands, indexed `specs` in `idx_products_fts`, and added `.jbm` to startup prefetching.
  - Migrated disjunctive facets (`count_json`/`select_json`/`filter_json_range`), filtered pagination (`Database::facet_rows`), product detail rendering, and SQL playground tests (`specs->>'processor'`, `specs->>'ram'`).
- **Frontend (`web/src/components/SqlWorkbench.tsx`, `FacetSidebar.tsx`, `types.ts`) & rebuilt assets (`crates/rizzdb-demo-shop/assets/`, `crates/rizzdb-otel/assets/`):**
  - Updated `SCHEMA_TABLES`, added the `"Laptop Specs (JSON)"` preset (`AVG(price_cents) / 100.0`), fixed `FacetCounts.bools` lookup in `FacetSidebar.tsx` so boolean feature facet counts render live values, and rebuilt both bundles.
- **Scripts (`scripts/demo-measure.py`, `scripts/bench/cloudrun-job/bench.py`):** Migrated laptop queries and schema definitions to `specs JSON NOT NULL` and `specs->>'processor'`/`specs->>'ram'`.
- **Verification:**
  - `node --check` on rebuilt `app.js` bundles and interactive headless Playwright + Chrome walkthrough across Laptops JSON facets (`32 GB` + `Backlit Keyboard`), JSON FTS (`OLED`), Product Detail specs, SQL Workbench `"Laptop Specs (JSON)"` preset, and Admin Products with screenshot inspection and zero console/page/HTTP errors.
  - `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`, `cargo xtask check-disallowed` (ratcheted `HISTORY_REFS` from 3365 to 3364), `cargo doc --workspace --no-deps` (default & `--all-features`), `cargo test --doc --workspace`, `scripts/records.py check`, `CHECK_SCRIPTS_SKIP_SHELLCHECK=1 scripts/check-scripts.py` (shellcheck not run).
  - `cargo nextest run --workspace --profile ci` (1503/1503 passed), `cargo nextest run --workspace --release --profile differentials` (132/132 passed), 45/45 loom tests, `scripts/check-bench-plain.py` (13/13 ok), standalone per-crate checks, `crash_loop` (4/4 passed), plus `RIZZDB_LSM_TINY=1` and `RIZZDB_STORAGE=column` on `rizzdb-index`, `rizzdb-demo-shop`, and all `json_*` SQL tests (fixed async scalar bitmap wait in `crates/rizzdb-query/tests/sql.rs`).

