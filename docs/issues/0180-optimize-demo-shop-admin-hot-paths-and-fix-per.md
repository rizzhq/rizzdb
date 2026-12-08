---
id: ISS-0180
title: "Optimize demo-shop admin hot paths and fix per-query tracing accuracy"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-0180 — Optimize demo-shop admin hot paths and fix per-query tracing accuracy

## Goal

In the 1M-product JSON-specs `rizzdb-demo-shop` traces, three admin endpoints remain slow due to
app-side query shapes and Rust-side post-processing, and two tracing inaccuracies obscure
per-query diagnostics:

1. `GET /api/inventory?q=Book&limit=25` takes `463–555 ms` because `admin_inventory` runs
   `WHERE (sku LIKE '%Book%' OR name LIKE '%Book%')` twice (for `COUNT(*)` and the page query),
   forcing two full 1M-row table scans instead of using the existing `idx_products_fts` index.
2. `GET /api/dashboard?window=7d|30d|all` takes `258–460 ms` with `117–133 ms` of Rust `gap_ms`
   because:
   - `top_products` executes `GROUP BY oi.product_id` without `ORDER BY rev DESC, units DESC LIMIT 10`,
     materializing and sorting tens of thousands of rows in Rust before truncating to 10.
   - The `product_events` funnel query fetches all 15k–63k rows (including seeded `order_*`
     sessions and unused `page_path`/`created_at_ms` columns) into Rust, allocates `String`s per
     row, and clones them across 5 `BTreeSet<String>` stages instead of filtering
     `session_id != '' AND session_id NOT LIKE 'order_%'` in SQL and computing per-session /
     per-user max funnel stages in a single zero-allocation pass (with a tiny 5-minute query for
     live online sessions).
3. `GET /api/customers?event=product_view&limit=25` takes `22–28 ms` scanning all 15k
   `product_events` rows into Rust instead of pushing `user_id > 0`, storefront session filtering,
   and `event_type IN (...)` into SQL `SELECT DISTINCT user_id`.
4. `Database::query_with_stats` (`crates/rizzdb/src/lib.rs`) computes `ordered_entries_asked` by
   diffing the engine-wide atomic counter, causing concurrent queries to bleed `ord_asked` counts
   into unrelated queries (for example `WITH top` in `/api/analytics` reporting `ord=9369`).
5. When a `rizzdb-demo-shop` API handler returns an error (such as HTTP 503
   `MemoryBudgetExceeded` or SQL errors), early `?` returns skip pushing `QueryTrace`, producing
   OTel error traces with zero DB spans.

When this issue closes, all three admin endpoints run in a fraction of their prior latency with
identical JSON output semantics, `ordered_entries_asked` is isolated per thread, and error-path
API requests still record their executed DB spans in OTel.

## Behavior

1. **Thread-local `ordered_entries_asked` (`rizzdb-txn`, `rizzdb`)**:
   - `rizzdb-txn` maintains a thread-local `Cell<usize>` incremented alongside the engine-wide
     `index_stats.ordered_entries_asked` atomic in `ordered.rs`, exposed via
     `rizzdb_txn::thread_ordered_entries_asked()`.
   - `Database::query_with_stats` diffs `thread_ordered_entries_asked()` around the query so
     concurrent queries on other threads never bleed counts into each other.
2. **`admin_inventory?q=` (`rizzdb-demo-shop`)**:
   - Non-numeric `q` searches use `FacetQuery::table("products").matching("idx_products_fts", search)`
     with `facet_rows` ordered by `(stock, id)` (preserving `low_stock_only` and `(stock, id)`
     keyset cursor pagination) instead of unindexed `LIKE '%...%'` full-table scans.
3. **`admin_dashboard` (`rizzdb-demo-shop`)**:
   - `top_products` pushes `ORDER BY rev DESC, units DESC LIMIT 10` into SQL.
   - Live online users (last 5 minutes) use a narrow `[online_cutoff, cur_end)` query; storefront
     funnel pushes `session_id != '' AND session_id NOT LIKE 'order_%'` into SQL (selecting only
     `session_id, user_id, event_type`) and computes cumulative stage counts via single-pass
     `HashMap<&str, u8>` / `HashMap<i64, u8>` max-stage tracking (identical results, zero per-row
     `String` clones).
4. **`admin_customers?event=` (`rizzdb-demo-shop`) & `O(N)` `SELECT DISTINCT` (`rizzdb-query`)**:
   - Pushes `user_id > 0`, `session_id != ''`, `session_id NOT LIKE 'order_%'`, and the
     funnel-stage / exact `event_type` predicate into SQL `GROUP BY user_id`.
   - Replaces the `O(N^2)` `Vec::contains` deduplication loop in `apply_distinct_and_offset`
     (`crates/rizzdb-query/src/sql/mod.rs`) with `O(N)` `GroupTable` + `key_hash` lookup while
     preserving first-seen row order and exact equality semantics.
5. **Error-path OTel DB spans (`rizzdb-demo-shop`)**:
   - Thread-local request trace collector in `otel.rs` cleared before API dispatch in `http.rs` and
     populated on both success and failure in `timed_query`, `timed_count`, and SQL/facet handlers;
     when an error response lacks a `"queries"` JSON field, `http.rs` forwards collected traces to
     `telemetry_sink.record` and `otel::record_api_request`.

## Tests

- Unit/integration test in `crates/rizzdb` verifying `query_with_stats().ordered_entries_asked` is
  isolated across concurrent threads.
- Existing `rizzdb-demo-shop` tests (`admin_lifecycle`, `otel_pipeline`, `http_api`, etc.) plus
  cursor round-trip verification for `/api/inventory?q=NordTech&` and OTel DB span recording on
  HTTP 400 error responses.
- Full 1M-product JSON-specs demo benchmark and OTel trace report comparing before/after.

## Outcome

Implemented all demo-shop admin hot-path optimizations, `O(N)` `SELECT DISTINCT`, thread-isolated
`ordered_entries_asked`, and error-path OTel DB span recording:

- [`crates/rizzdb-txn/src/ordered.rs`](../../crates/rizzdb-txn/src/ordered.rs),
  [`crates/rizzdb-txn/src/lib.rs`](../../crates/rizzdb-txn/src/lib.rs),
  [`crates/rizzdb/src/lib.rs`](../../crates/rizzdb/src/lib.rs): added thread-local
  `THREAD_ORDERED_ENTRIES_ASKED` / `thread_ordered_entries_asked()` incremented alongside the
  engine-wide atomic in `ordered.rs`, and switched `Database::query_with_stats` to diff the
  thread-local counter so concurrent queries no longer bleed `ordered_entries_asked` counts.
- [`crates/rizzdb-query/src/sql/mod.rs`](../../crates/rizzdb-query/src/sql/mod.rs): replaced the
  `O(N^2)` `Vec::contains` loop in `apply_distinct_and_offset` with `O(N)` `GroupTable` +
  `key_hash` deduplication preserving first-seen row order.
- [`crates/rizzdb-demo-shop/src/admin.rs`](../../crates/rizzdb-demo-shop/src/admin.rs):
  - Routed non-numeric `q` searches in `admin_inventory` through
    `FacetQuery::table("products").matching("idx_products_fts", search)` + `facet_rows` ordered by
    `(stock, id)` with `low_stock_only` and `(stock, id)` cursor pagination.
  - Added `ORDER BY rev DESC, units DESC LIMIT 10` to `admin_dashboard`'s `top_products` query,
    split the 5-minute live-online query onto `[online_cutoff, cur_end)`, pushed
    `session_id != '' AND session_id NOT LIKE 'order_%'` into SQL for the storefront funnel, and
    computed cumulative funnel counts via single-pass `HashMap<&str, u8>` / `HashMap<i64, u8>`.
  - Pushed `user_id > 0`, storefront session filtering, and `event_type` stage predicates into
    `GROUP BY user_id` in `admin_customers?event=`.
- [`crates/rizzdb-demo-shop/src/otel.rs`](../../crates/rizzdb-demo-shop/src/otel.rs),
  [`crates/rizzdb-demo-shop/src/http.rs`](../../crates/rizzdb-demo-shop/src/http.rs),
  [`crates/rizzdb-demo-shop/src/shop.rs`](../../crates/rizzdb-demo-shop/src/shop.rs): added
  per-thread request trace collection (`clear_request_traces` / `push_request_trace` /
  `take_request_traces`) so HTTP 400/503/500 error responses still emit their executed DB spans to
  OTel.
- [`crates/rizzdb/tests/facade_and_server.rs`](../../crates/rizzdb/tests/facade_and_server.rs) and
  [`crates/rizzdb-demo-shop/tests/admin_lifecycle.rs`](../../crates/rizzdb-demo-shop/tests/admin_lifecycle.rs):
  added `query_with_stats_ordered_entries_asked_is_isolated_per_thread`, `/api/inventory?q=NordTech&`
  cursor round-trip verification, and HTTP 400 error-path OTel DB span verification.

Measured on the 1M-product JSON-specs `rizzdb-demo-shop` database (release build):

- `GET /api/inventory?q=Book&limit=25`: `554.65 ms` baseline / `462.71 ms` pre-`ISS-0180` →
  `13.71 ms` warm (`10.48 ms` DB, FTS `facet_rows` `5.84 ms` — `34×–40×` faster).
- `GET /api/dashboard?window=30d`: `259.34 ms` (`133.03 ms` gap) → `110.51 ms` (`24.59 ms` gap,
  `2.3×` faster); `window=all`: `258.39 ms` → `105.19 ms` (`2.5×` faster); `window=7d`: `77.70 ms`
  (`7.82 ms` gap).
- `GET /api/analytics` `WITH top` `ord_asked`: `9,369` (cross-thread bleed) → `0` (exact).
- Peak RSS across all 248 scenario requests: `467 MiB` (`489.7 MB`, down from `952 MiB` baseline);
  `248/248` `200 OK` (0 errors).

Verified with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`,
`cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (and
`--all-features`), `cargo test --doc --workspace`, `cargo nextest run --workspace --profile ci`,
`cargo nextest run --workspace --release --profile differentials`, 45 loom tests (`rizzdb-txn`,
`rizzdb-lsm`, `rizzdb-index`), `scripts/check-bench-plain.py`, `RIZZDB_STORAGE=column` query
tests, and `scripts/records.py check`. No ADR required.

