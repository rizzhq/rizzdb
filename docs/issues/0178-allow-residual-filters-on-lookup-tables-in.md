---
id: ISS-0178
title: "Allow residual filters on lookup tables in streaming Top-N PK lookup joins"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-0178 — Allow residual filters on lookup tables in streaming Top-N PK lookup joins

## Goal

When a `LIMIT k` (with optional `ORDER BY` on the driving table) sits over a chain of `INNER` or
`LEFT` PK-lookup joins and any lookup-side `TableScan` carries pushed-down filters (for example
`SELECT u.id, up.status FROM users u JOIN user_profiles up ON up.user_id = u.id WHERE up.status = 'active' ORDER BY u.id ASC LIMIT 26`),
`pk_lookup_target` rejects the lookup table because `!filters.is_empty()`. The query falls back to
scanning and hash-joining both tables in full (`50.05 ms`, `39,399` scanned rows in the 1M-product
demo's `GET /api/customers?status=active&limit=25`, versus `< 3 ms` unfiltered).

The same restriction also prevents `eval_join_inputs`'s small-side `lookup_by_keys` optimization
from doing batched PK lookups when the large PK-joined table has a residual filter (such as
`WITH top AS (...) SELECT ... FROM top JOIN products p ON p.id = top.product_id WHERE p.in_stock = true`).

When this issue closes, `pk_lookup_target` carries the lookup table's pushed-down filters, both
streaming Top-N PK lookup joins (`join/lookup.rs`) and small-side `lookup_by_keys` (`join.rs`)
fetch any extra filter columns alongside the projected output columns, evaluate the residual
filters per fetched row, and keep bounded memory and exact SQL semantics (including `INNER`
window widening / hash-join fallback and `LEFT` NULL-padding).

## Behavior

1. `PkLookup` holds `filters: &'p [BoundExpr]`, and `pk_lookup_target` accepts `TableScan` nodes
   with non-empty `filters` (still requiring `force: None` and a single-column primary key at
   `pos`).
2. `eval_join_inputs` (`join.rs`) preserves the preference for driving from the filtered side when
   both sides of a PK-to-PK join are `TableScan`s and only one is filtered; when a non-PK or
   filtered side produces `<= KEY_LOOKUP_MAX_KEYS` rows, `lookup_by_keys` fetches `needed` plus
   filter-referenced columns, filters matched rows via `row_matches_filters`, and projects back to
   `needed`.
3. `try_eval_limit_pk_lookup_join` (`join/lookup.rs`) appends any filter-referenced `ColumnId`s
   not already in `needed` to each step's `fetch_cols`, evaluates `step.target.filters` against
   each fetched parent row, and records `None` in `distinct_to_row` when a row fails the filter:
   - `INNER JOIN` drops non-matching driving rows and widens `window` up to `TOP_K_MAX_LIMIT`
     before falling back to hash join (`Ok(None)`), matching existing semantics.
   - `LEFT JOIN` (where `TableScan.filters` only holds `ON`-clause predicates, never `WHERE`
     predicates) preserves the driving row with NULLs for the right-side columns.
   - `parent_cols` stores only the `needed` output columns (filter-only columns are discarded).
4. `push_down_predicates` (`rewrite.rs`) pushes right-only `ON`-clause conjuncts from
   `Join.filter` into the right child (valid for `Inner`, `Left`, `Semi`, and `Anti` joins) and
   left-only `ON`-clause conjuncts into the left child for `Inner` joins only, so `LEFT JOIN`
   queries with right-side `ON` filters qualify for PK lookup joins and indexed right-side scans
   while preserving exact outer-join semantics for left-only `ON` predicates.

## Tests

- Integration tests in `crates/rizzdb-query/tests/sql.rs` on synthetic schemas (`row` and `column`
  storage) verifying:
  - `INNER JOIN` with dense and sparse lookup-side filters under `ORDER BY ... LIMIT ... OFFSET`
    inside a tight `QueryMemoryPool` (proving no full-table hash build), including filter-only
    columns not in `SELECT`.
  - Window widening and automatic fallback to hash join when a sparse lookup filter drops more
    rows than `TOP_K_MAX_LIMIT`.
  - `LEFT JOIN` with a lookup-side `ON` predicate (NULL-pads non-matching rows) vs a `WHERE`
    predicate on the right table (filters out NULL-padded rows).
  - Chained 3-way PK lookup joins with filters on multiple lookup tables.
  - Small-side CTE/subquery joined to a filtered PK lookup table (`lookup_by_keys`) inside a
    tight memory pool.
  - Uncommitted transaction overlay (inserted/updated/deleted rows on the filtered lookup table).

## Outcome

Implemented residual-filter evaluation on PK-looked-up join tables and single-side `ON`-clause
predicate pushdown:

- [`crates/rizzdb-query/src/join.rs`](../../crates/rizzdb-query/src/join.rs): generalized
  `eval_row_expr` into `eval_expr_with` + `row_matches_filters` for projected rows; added
  `filters: &'p [BoundExpr]` to `PkLookup` and allowed non-empty `filters` in `pk_lookup_target`;
  updated `eval_join_inputs` to preserve driving from the filtered side on PK-to-PK joins while
  enabling `lookup_by_keys` on filtered PK lookup targets (fetching filter-only columns alongside
  needed output columns, evaluating `target.filters`, and truncating back to projected columns).
- [`crates/rizzdb-query/src/join/lookup.rs`](../../crates/rizzdb-query/src/join/lookup.rs):
  extended `step_fetch_specs` to fetch filter-only columns alongside output columns, filtered
  fetched parent rows via `row_matches_filters` before packing only the output prefix into
  `parent_cols`, and added selectivity-based early fallback (`driving_len >= 100` with `cur_len == 0`
  or `driving_len * count > TOP_K_MAX_LIMIT * cur_len`) so highly selective lookup filters bail out
  to the general indexed join path instead of issuing futile PK probes up to `TOP_K_MAX_LIMIT`.
- [`crates/rizzdb-query/src/rewrite.rs`](../../crates/rizzdb-query/src/rewrite.rs): updated
  `push_down_predicates` on `LogicalPlan::Join` to push right-only `ON`-clause conjuncts into the
  right child (valid for `Inner`, `Left`, `Semi`, and `Anti`) and left-only `ON`-clause conjuncts
  into the left child for `Inner` joins only.
- [`crates/rizzdb-query/tests/sql.rs`](../../crates/rizzdb-query/tests/sql.rs): added
  `limit_pk_lookup_join_and_key_lookup_evaluate_residual_filters` across `row` and `column` storage
  covering dense/sparse lookup filters, tight `512 KiB` `QueryMemoryPool`, fallback past
  `TOP_K_MAX_LIMIT`, `LEFT JOIN` right-only `ON` vs `WHERE` vs left-only `ON` predicates, chained
  3-way filtered lookup joins, small-side CTE `lookup_by_keys` with a filtered PK table, and
  uncommitted transaction overlays.

Measured on the 1M-product JSON-specs `rizzdb-demo-shop` database (release build):

- `GET /api/customers?status=active&limit=25` filtered PK lookup join query: `50.05 ms` (`39,399`
  scanned rows) → `0.54 ms` warm / `0.72 ms` cold (`104` rows fetched, `~92×` faster); endpoint
  wall time `61.08 ms` → `18.67 ms`.
- `GET /api/customers?role=vip&limit=25` (0 matching rows, highly selective filter): `0.55 ms`
  warm / `0.85 ms` cold (`2.84 ms` end-to-end) thanks to selectivity-based early fallback.
- `GET /api/customers` scenario p95: `66.92 ms` → `31.68 ms`; 248/248 scenario requests `200 OK`
  (0 errors).

Verified with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`,
`cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (and
`--all-features`), `cargo test --doc --workspace`, `cargo nextest run --workspace --profile ci`
(`1,517/1,517`), `cargo nextest run --workspace --release --profile differentials` (`133/133`),
`scripts/check-bench-plain.py`, `RIZZDB_STORAGE=column cargo nextest run -p rizzdb-query --profile ci`
(`178/178`), and `scripts/records.py check`. No ADR required (local planner/executor optimization
within existing join architecture).

