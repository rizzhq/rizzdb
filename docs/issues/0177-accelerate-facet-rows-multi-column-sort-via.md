---
id: ISS-0177
title: "Accelerate facet_rows multi-column sort via bitmap bucket pruning and PK/ordered walks"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-0177 — Accelerate facet_rows multi-column sort via bitmap bucket pruning and PK/ordered walks

## Goal

`facet_rows` misses its fast paths whenever `ORDER BY` has a trailing tie-breaker (e.g. `ORDER BY rating_tenths DESC, id ASC LIMIT 4`) or an equality filter pins the leading column of a composite ordered index (e.g. `WHERE category_id = 1 ... ORDER BY price_cents ASC, id ASC LIMIT 24`):

1. `page_by_values` only accepts a 1-column `ORDER BY` (`let &[(c, order)] = keys else { return Ok(None); }`), even when `keys[0]` is a low-cardinality bitmap-indexed column whose spanning bucket is 25×–100× smaller than the full matched set.
2. `page_of_set` has no primary-key tree walk (`key_entries_within`), so ordering a dense candidate set by `id ASC/DESC` (either directly or as the tie-breaker inside a bitmap bucket) fetches and sorts every candidate's `id` column.
3. `walk_sorted` only checks ordered indexes at prefix offset `m = 0` over `KeyRange::all()`, ignoring equality-prefixed composite ordered indexes such as `(category_id, price_cents, id)`.

In the 1M-product `rizzdb-demo-shop` trace:
- `GET /api/suggest?q=` (`FACET ROWS products WHERE in_stock = true ORDER BY rating_tenths DESC, id ASC LIMIT 4`) fetches and sorts all `899,155` rows (`22.5 MiB`) and takes `122 ms` (`473 ms` cold) to return 4 rows.
- Filtered catalog `FACET ROWS` queries with `ORDER BY rating_tenths DESC, id DESC` or `ORDER BY price_cents ASC, id ASC` fetch and sort all `5,811` matching rows instead of pruning to the spanning rating bucket or walking the category-prefixed ordered index.

When this issue closes:
- `Txn::index_entries_within_range` accepts a `KeyRange` (with `index_entries_within` delegating to `&KeyRange::all()`), and `Txn::key_entries_within` walks primary-key entries in ASC/DESC order filtered by a `Candidates` bitmap.
- `page_by_values` generalizes to multi-column `keys = [(c, order), tail @ ..]`, pruning to only the spanning bitmap bucket(s) of `c` and resolving each bucket's `(skip, keep)` window via PK walk, equality-prefixed ordered-index walk, or bucket-only column fetch.
- `walk_sorted` matches equality prefixes pinned by single-value unbanded `whole.filters`/`whole.selections` and chooses the index with the smallest estimated range.
- `page_of_set` also uses `walk_pk_sorted` directly when `keys` matches the table's primary key.

## Behavior

- **`crates/rizzdb-txn/src/ordered.rs` & `crates/rizzdb-txn/src/txn/read.rs`:**
  - Add `Txn::index_entries_within_range(i, range, desc, limit, tie, allowed, max_entries)` and keep `Txn::index_entries_within` delegating to it with `&KeyRange::all()`.
  - Add `Txn::key_entries_within(table, desc, limit, allowed, max_entries) -> Result<Option<Vec<RowId>>>` walking committed primary-key entries in ascending or descending order (returning `Ok(None)` when the transaction has uncommitted writes on `table` or when `max_entries` is exceeded).
- **`crates/rizzdb-query/src/reader.rs`:**
  - Expose `Reader::index_entries_within_range` and `Reader::key_entries_within` (defaulting to `Ok(None)`, implemented for `Txn` under `Phase::OrderedRead`).
- **`crates/rizzdb-query/src/facets.rs`:**
  - Add `walk_pk_sorted` matching full primary-key order (ASC/DESC, non-`Float64`) with the same `expected * 16 <= kept` selectivity guard as `walk_sorted`.
  - Extend `walk_sorted` to extract single-value unbanded equality pins from `whole.filters` and `whole.selections`, match ordered indexes with prefix `cols[0..m]` (`m >= 0`), prefer the smallest estimated range, and call `Reader::index_entries_within_range`.
  - Extend `page_by_values` to support `keys = [(c, order), tail @ ..]` (non-`Float64` `c`), resolving each spanning value bucket's `(skip, keep)` slice via `walk_pk_sorted`, `walk_sorted`, or bucket-only column sort (`page_of_candidates_by_columns`).

## Tests

- SQL/API integration tests in `crates/rizzdb-query/tests/sql.rs` (synthetic non-demo schemas, `row` and `column` storage):
  - `facet_rows` with `ORDER BY rating DESC, id ASC LIMIT 5` and `ORDER BY rating DESC, id DESC LIMIT 5 OFFSET 3` (spanning single and multiple buckets) matches brute-force sort exactly while fetching bounded rows (far fewer than total matched).
  - `facet_rows` with `ORDER BY id ASC/DESC LIMIT 5` uses `key_entries_within` and matches brute-force sort.
  - `facet_rows` with equality filter `cat = 1` and `ORDER BY price ASC, id ASC LIMIT 5` uses the `(cat, price, id)` composite ordered index and matches brute-force sort.
  - Uncommitted transaction write overlay falls back cleanly and produces exact results.
  - Existing facet differential tests (`json_facets_differential_bitmap_vs_fetch_vs_scan_and_facet_rows` and `rizzdb-query::facets`) pass unchanged.
  - Live 1M-product `rizzdb-demo-shop` re-measurement verifying `GET /api/suggest?q=` drops from `~122 ms` (`899k` rows) to `< 5 ms`.

## Outcome

Implemented multi-column bitmap bucket pruning, primary-key tree walks, and equality-prefixed ordered-index walks for `facet_rows`:

- **`crates/rizzdb-txn/src/ordered.rs` & `crates/rizzdb-txn/src/txn/read.rs`:**
  - Added `Txn::index_entries_within_range` accepting a `KeyRange` (keeping `Txn::index_entries_within` delegating with `&KeyRange::all()`).
  - Added `Txn::key_entries_within` walking committed primary-key entries in ASC or DESC order filtered by a `Candidates` bitmap, with write-set and `max_entries` fallback.
- **`crates/rizzdb-query/src/reader.rs`:** Exposed `Reader::index_entries_within_range` and `Reader::key_entries_within` (implemented on `Txn` under `Phase::OrderedRead`).
- **`crates/rizzdb-query/src/facets.rs`:**
  - Generalized `page_by_values` to multi-column `keys = [(c, order), tail @ ..]`, pruning to only the spanning bitmap bucket(s) of `keys[0]` and resolving each bucket's `(skip, keep)` slice via `walk_pk_sorted`, `walk_sorted`, or bucket-only column sort (`page_of_candidates_by_columns`).
  - Added `walk_pk_sorted` matching full primary-key order (ASC/DESC, non-`Float64`) under the selectivity guard.
  - Extended `walk_sorted` to extract single-value unbanded equality pins from `whole.filters` and `whole.selections`, match ordered indexes with prefix `cols[0..m]`, prefer the smallest estimated range, and walk via `index_entries_within_range`.
- **`crates/rizzdb-query/tests/sql.rs`:** Added `facet_rows_bitmap_bucket_pruning_pk_walk_and_eq_prefixed_ordered_walk` across `column` and `row` storage covering bucket-pruned multi-column sort, PK-walk-inside-bucket, cross-bucket `OFFSET`, direct PK walk, equality-prefixed ordered walk, and uncommitted write overlays.

Live 1M-product JSON-specs `rizzdb-demo-shop` re-measurement:
- `GET /api/suggest?q=` (`FACET ROWS products WHERE in_stock = true ORDER BY rating_tenths DESC, id ASC LIMIT 4`): `122.26 ms` (`473 ms` cold baseline, `899,155` rows fetched) → `5.06 ms` wall / `3.38 ms` DB (`24×–93×` faster).
- `GET /api/products?category=1&brand=NordTech&s2=64%20GB&limit=24`: `89.00 ms` → `59.31 ms` (`33%` faster; remaining time is JSON facet counting while `FACET ROWS` drops to `~2 ms`).

Verification: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (default & `--all-features`), `scripts/records.py check`, `cargo test --doc --workspace`, `cargo nextest run --workspace --profile ci` (1516 passed), `cargo nextest run --workspace --release --profile differentials` (133 passed), `scripts/check-bench-plain.py` (13 ok), `RIZZDB_STORAGE=column` on `rizzdb-query` (177 passed), `cargo check -p rizzdb-txn --all-targets`, and all 45 loom tests (`rizzdb-index`, `rizzdb-lsm`, `rizzdb-txn`).


