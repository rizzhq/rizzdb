# Phase 53 — Demo E-shop Super-UX: Search/Typeahead & Disjunctive Per-Category Faceting (ISS-0026)

- **Status:** Closed (2026-12-01)
- **Roadmap item:** ISS-0026 (depends on ISS-0024)
- **Goal:** Upgrade `crates/rizzdb-demo-shop` into a best-in-class electronics storefront UX showcasing RizzDB's native roaring-bitmap **disjunctive faceting** (`FacetQuery`), live grouped **search & autocomplete/typeahead**, **16 domain-specific facets per category** across 6 widget types, and the persistent **SQL & Engine Latency Inspector**.

## Scope

1. **Public Facade (`crates/rizzdb`):**
   - Expose `Database::facets(&self, query: &FacetQuery) -> Result<(FacetCounts, FacetPath)>` and re-export `FacetQuery`, `FacetPath`, `FacetCounts`, `FacetBy`, `Expr`, `col`, `lit` from `rizzdb` so embedded applications can directly leverage RizzDB's native roaring-bitmap disjunctive faceting engine.
2. **Per-Category Facet Registry & Rich Schema (`crates/rizzdb-demo-shop/src/facets.rs`, `seed.rs`):**
   - Extend `products` with `search_text` (lowercased searchable text), `color`, `warranty_months`, 6 categorical attributes (`attr_s1..attr_s6`, `BITMAP` indexed), 2 numeric range attributes (`attr_n1..attr_n2`, `ORDERED` indexed), and 3 boolean attributes (`attr_b1..attr_b3`, `BITMAP` indexed).
   - Define 16 realistic facets per category across all 8 categories (Laptops, Audio, Monitors, Keyboards, Storage, Networking, Cameras, Smart Home) using 6 widget types: `range`, `checkbox`, `chips`, `swatch`, `toggle`, `rating`.
3. **True Disjunctive Faceting & Autocomplete API (`shop.rs`, `http.rs`):**
   - `GET /api/categories` — category list + per-category facet schema.
   - `GET /api/suggest?q=...&category=...` — debounced grouped autocomplete returning matching categories, brands, attribute/spec suggestions, and top products with latency trace.
   - `GET /api/products` — multi-value disjunctive filters (`OR` within each facet, `AND` across facets) using RizzDB's native `Database::facets(&FacetQuery)` (`FacetPath::Bitmap` / `FacetPath::Fetch` / `FacetPath::Scan`) for instant disjunctive counts + numeric min/max bounds, falling back to single-pass filtered aggregation when free-text `q` is active.
   - `GET /api/products/:id` — full product detail with decoded category-specific specs table + `EventStore` view mark.
4. **Modern Storefront UI (`assets/index.html`, `assets/styles.css`, `assets/app.js`):**
   - Clean modular storefront served from the Rust binary (zero Node/CDN build dependency, fast Cloud Run cold start).
   - Sticky search header with grouped keyboard-navigable autocomplete dropdown (`↑`/`↓`/`Enter`/`Esc`, `<mark>` highlighting, `/` shortcut).
   - Category navigation strip, per-category collapsible parametric facet sidebar (6 widget types, search-within-facet, live disjunctive counts, dual-thumb range sliders, color swatches, star-rating pills, boolean toggles), active filter chips bar, URL query-state sync, product detail modal with full specs table, responsive mobile filter drawer.
   - Preserves and enhances the persistent dark **RizzDB SQL & Engine Latency Inspector** docked at the bottom (displaying `FacetPath::Bitmap`/`Fetch`/`Scan`, SQL statements, `EventStore` ops, and exact ms).
5. **Verification:**
   - Integration tests in `tests/http_api.rs` verifying disjunctive facet count invariants, ≥10 facets per category across all 8 categories, `/api/suggest` autocomplete, and medium-scale (`10k` products) latency smoke test.

## Outcome

- Exposed native roaring-bitmap disjunctive faceting on the public facade (`Database::facets` + re-exported `FacetQuery`, `FacetPath`, `FacetBy`, `FacetCounts`, `Expr`, `col`, `lit` in `crates/rizzdb`).
- Added `crates/rizzdb-demo-shop/src/facets.rs` defining **17 facets per category** across all 8 categories (6 shared + 6 category text + 2 category numeric ranges + 3 category booleans) across **6 widget types** (`range`, `checkbox`, `chips`, `swatch`, `toggle`, `rating`), backed by real `BITMAP` and `ORDERED` secondary indexes on `products`.
- Upgraded `shop.rs` and `http.rs` with `/api/categories`, `/api/suggest` (grouped live typeahead: categories, brands, matching specs, top products), and true disjunctive faceting on `/api/products` via `Database::facets(&FacetQuery)` (automatic `Bitmap`/`Fetch`/`Scan` paths) plus single-pass disjunctive `SearchScan` when free-text `q` is active.
- Replaced `src/ui.html` with modular embedded storefront assets (`assets/index.html`, `assets/styles.css`, `assets/app.js`) featuring keyboard-navigable grouped autocomplete, URL query-state sync, dual-thumb range sliders, color swatches, star-rating pills, product detail modal with full 11-row spec sheet, responsive mobile filter drawer, and the persistent dark **RizzDB Live Query & Facet Engine Log**.
- **Measured (`--scale medium`, release: 10k products, 10k users, 40k orders, ~100k order items, 86k events, 22 secondary indexes):**
  - Seed: `3.13 s`, `21.04 MiB` on disk; cold reopen: `1.85 s`.
  - `/api/categories` (`FACETS [Bitmap]`): `0.058 ms`.
  - `/api/products` with 15 disjunctive facets (`FACETS [Bitmap]` + paginated SQL): `1.15 ms` facets + `0.60 ms` SQL (`4.67 ms` HTTP total).
  - `/api/products` with numeric range sliders (`FACETS [Fetch]`): `7.24 ms` facets.
  - `/api/suggest?q=oled`: `19.05 ms` HTTP total.
  - `/api/products?q=nordtech+oled` (`SearchScan` disjunctive): `63.36 ms` HTTP total.
- **Verification:** local checks only (`cargo fmt --all --check`, `cargo clippy`, `cargo xtask check-disallowed`, `cargo nextest run --workspace --profile ci`, `cargo doc --workspace --no-deps`, `node --check assets/app.js`, and medium-scale release smoke run).
