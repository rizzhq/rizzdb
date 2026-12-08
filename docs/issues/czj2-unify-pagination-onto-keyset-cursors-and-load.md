---
id: ISS-czj2
title: "Unify pagination onto keyset cursors and Load More across Storefront, Orders, Reviews, and OTel"
status: done
priority: P1
milestone: MS-0017
depends: []
adrs: [ADR-0032]
created: 2026-12-08
closed: 2026-12-08
---

# ISS-czj2 — Unify pagination onto keyset cursors and Load More across Storefront, Orders, Reviews, and OTel

## Goal

After `ISS-0161` and `ISS-0162` moved Admin tables onto keyset cursor pagination (`?after=` / `?before=`) with `Load more`, the Storefront catalog (`GET /api/products`) still used `?page=N` + `OFFSET` (and `StoreFilter.page` in the UI), while My Orders (`OrdersView.tsx`), Product Reviews (`GET /api/products/:id/reviews` + `ProductDetailView.tsx`), and OTel Traces/Logs (`GET /api/otel/traces`, `GET /api/otel/logs`, `MonitoringApp.tsx`) only fetched a fixed first slice without cursor pagination.

When this issue closes:
- **Engine (`rizzdb-txn`, `rizzdb-query`, `rizzdb`)**:
  - `Txn::key_entries_within_range` accepts an encoded `KeyRange` for bounded PK walks.
  - `Database::facet_rows_after` (and `rizzdb_query::facet_rows_after`) performs O(limit) keyset seeks on sorted `FacetQuery` results across all paths (`page_by_values` bucket skipping, `walk_pk_sorted` bounded PK walk, `walk_sorted` `KeyRange::index_tuple` ordered-index seek, column-only fallback, and residual-filter fallback) without `OFFSET`.
- **Storefront `/api/products` (`crates/rizzdb-demo-shop`)**:
  - `?page=` is completely removed from `ProductFilter`, `http.rs`, `shop.rs`, `web/src/`, `tests/`, and `scripts/demo-measure.py`; zero `OFFSET` remains in `crates/rizzdb-demo-shop`.
  - `GET /api/products` uses `?after=` / `?before=` keyset cursors across all sort modes (`featured` via `(in_stock, rating_tenths, id)`, `price`/`-price` via `(price_cents, id)`, `rating`/`-rating` via `(rating_tenths, id)`, `id`/`-id` via `id`, and FTS BM25 relevance via `r_{idx}`), returning the uniform cursor contract (`total`, `limit`, `has_more`, `has_prev`, `next_cursor`, `prev_cursor`).
- **Product Reviews (`GET /api/products/:id/reviews`)**:
  - Supports `?after=` / `?before=` keyset cursors (`r.id DESC`), returns exact `total`/`count`, `avg_rating`, and `histogram` across all published reviews of the product, plus `has_more`, `has_prev`, `next_cursor`, `prev_cursor`.
- **OTel Traces & Logs (`crates/rizzdb-otel`)**:
  - `GET /api/otel/traces` (`{start_ns}_{trace_id}`) and `GET /api/otel/logs` (`{timestamp_ns}_{id}`) support `?after=` / `?before=` keyset cursors and return `limit`, `has_more`, `has_prev`, `next_cursor`, `prev_cursor`.
- **Frontend (`web/src/`)**:
  - Shared `Pagination.tsx` (`Load N more`, supporting both known `total` and open-ended streams where `total` is omitted) is used consistently across Storefront (`StoreView.tsx`), Admin tables (`AdminView.tsx`), My Orders (`OrdersView.tsx`), Product Reviews (`ProductDetailView.tsx`), and OTel Traces & Logs (`MonitoringApp.tsx`), all appending via `?after=next_cursor` with deduplication and stale-request guards.
  - `StoreFilter` no longer has a `page` field; `scripts/demo-measure.py` uses keyset cursors instead of `?page=`.

## Outcome

- **Engine (`rizzdb-txn`, `rizzdb-query`, `rizzdb`)**:
  - Added `Txn::key_entries_within_range` and `Reader::key_entries_within_range` for bounded PK-tree walks within a candidate bitmap.
  - Added `rizzdb_query::facet_rows_after` and `Database::facet_rows_after` supporting exclusive keyset seeks across bitmap bucket pruning (`page_by_values`), bounded PK walks (`walk_pk_sorted`), ordered-index seeks (`walk_sorted` via `KeyRange::index_tuple`), column-only fallback, and residual-filter fallback. Amended `ADR-0032` with the contract and added integration test `facet_rows_after_matches_full_sorted_order_across_all_paths` in `crates/rizzdb/tests/facade_and_server.rs`.
- **Demo Shop & OTel Backends**:
  - Removed `?page=` and all SQL `OFFSET` clauses from `ProductFilter`, `crates/rizzdb-demo-shop/src/http.rs`, `shop.rs`, and `scripts/demo-measure.py`. Converted Storefront `GET /api/products` across all sort modes (`featured`, `price`/`-price`, `rating`/`-rating`, `id`/`-id`, JSON spec filters, FTS BM25 rank `r_{idx}`, and FTS explicit sorts) to `?after=` / `?before=` keyset cursors returning `total`, `limit`, `has_more`, `has_prev`, `next_cursor`, `prev_cursor`.
  - Added keyset cursor pagination (`r.id DESC`) and full-product summary stats (`total`, `count`, `avg_rating`, `histogram`) to `GET /api/products/:id/reviews`.
  - Added keyset cursor pagination (`{start_ns}_{trace_id}` and `{timestamp_ns}_{id}`) to `GET /api/otel/traces` and `GET /api/otel/logs` in `crates/rizzdb-otel`.
- **Frontend (`web/src/` + rebuilt assets)**:
  - Removed `StoreFilter.page` from `types.ts`, `url.ts`, `FacetSidebar.tsx`, `StoreView.tsx`, and `shop.tsx`.
  - Extended shared `Pagination.tsx` to support optional `total`, `itemLabel`, and `bar` / `centered` variants, and wired cursor-based `Load more` (with deduplication and stale-request guards, plus live-poll top-merge in `MonitoringApp.tsx`) across Storefront, Product Reviews, My Orders, Admin tables, and OTel Traces & Logs.
- **Verification**:
  - `npm --prefix web run check` (`tsc --noEmit` + Vite builds for both bundles) passed.
  - Headless Chrome Playwright walkthrough verified `Load more` via `?after=` across Storefront (24 → 48 featured & price), Product Reviews (20 → 27), Admin Orders (25 → 50), Monitoring Traces (60 → 120), Monitoring Logs (100 → 132), and My Orders with 0 `?page=` calls, 0 console/page errors, 0 failed HTTP requests, and visual inspection of all 6 screenshots.
  - `CHECK_SCRIPTS_SKIP_SHELLCHECK=1 scripts/check-scripts.py` passed (`shellcheck` not run in cloud environment).
  - Full Rust verification passed: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`, `cargo xtask check-disallowed`, `scripts/records.py check`, `cargo doc --workspace --no-deps` (default & `--all-features`, `-D warnings`), `cargo test --doc --workspace`, `cargo nextest run --workspace --profile ci` (1519/1519 passed), `scripts/check-bench-plain.py` (13/13), per-crate `cargo check --all-targets`, release differentials (133/133 after re-running pre-existing proptest randomness flake in `rizzdb-lsm::tree::deep_trees_read_equal_the_model_and_settle`), 45/45 loom tests, plus `RIZZDB_STORAGE=column` (228/228) and `RIZZDB_LSM_TINY=1` (228/228) across `rizzdb`, `rizzdb-query`, `rizzdb-demo-shop`, and `rizzdb-otel`.


