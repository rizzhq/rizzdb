---
id: ISS-egeb
title: "Optimize ordered-index plus JSON-filter Top-N pushdown and multi-index concurrent checkout throughput"
status: done
priority: P1
milestone: MS-0022
depends: []
created: 2026-12-11
closed: 2026-12-12
---

# ISS-egeb — Optimize ordered-index plus JSON-filter Top-N pushdown and multi-index concurrent checkout throughput

## Goal

The PostgreSQL + extensions evaluation (`ISS-pntd`, [pg-extensions-eval.md](../experiments/pg-extensions-eval.md))
exposed two concrete performance gaps on the 400k-row e-shop workload over `rizzdb-server`:

1. **`json_attr_filter` Top-N (`3.43 ms` vs. PostgreSQL `0.31–0.40 ms`):**
   `SELECT id, name, price_cents FROM products WHERE category_id = 1 AND specs->>'display' = 'oled' ORDER BY price_cents ASC, id ASC LIMIT 20`
   does not combine the ordered `(category_id, price_cents, id)` index scan with early-exit JSON
   filtering (or JSON bitmap pre-intersection), scanning and sorting all matching rows instead.
2. **8-client concurrent ACID checkout (`311 tx/s`, p99 `86.6 ms` vs. PG 16 `582 tx/s`, p99 `24.6 ms`):**
   Multi-statement checkouts updating column-primary `products` with 4 secondary indexes (ordered,
   bitmap, JSON bitmap, and FTS) plus inserting into 2 column-primary tables showed higher tail
   latency (`21.9 ms` p99 on `oltp_product_update_1c`) and lower 8-client throughput than PG 16 on
   a 2-vCPU host.

Profile both paths, push ordered-index streaming + JSON residual/bitmap evaluation under `LIMIT`,
and eliminate contention / tail spikes on multi-index column-primary updates.

## Behavior

- **Part 1 — Ordered-index + JSON-filter Top-N pushdown (`crates/rizzdb-query/src/sql/json_pushdown.rs` & `expr_eval.rs`):**
  - When a non-aggregate, non-`DISTINCT` single-table query has JSON filters answered by a live
    `JsonBitmap` index (optionally combined with scalar `range_filters` / `BitmapScan`), no
    residual `post_filter` or `text_filters`, an `ORDER BY` over plain non-nullable non-`Float64`
    columns, and a `LIMIT` (with optional `OFFSET`):
    1. Extract pinned single-value equality filters from `range_filters` (`Bound::Included(v) ==
       Bound::Included(v)`).
    2. Search readable ordered indexes for one whose leading equality prefix `eq[..m]` (or empty
       prefix `m == 0`) is followed immediately by `ORDER BY` columns matching
       `match_ordered_direction(&def, idx, m, &order_cols)`, or whose `ORDER BY` matches the
       table's primary key (`key_entries_within`) when `m == 0`.
    3. Verify every `range_filters` conjunct is covered either by the already-intersected scalar
       bitmap or by `eq[..m]`.
    4. Walk `reader.index_entries_within_range` (or `reader.key_entries_within`) with the `JsonBitmap`
       candidate `Candidates` bitmap, stopping as soon as `offset + limit` matching rows are found
       (bounded walk falling back cleanly to the existing scan/sort path if the walk exhausts its
       probe budget on very sparse predicates).
    5. Try this ordered Top-N walk BEFORE the full-scan `choose_bitmap_vs_scan` selectivity cutoff
       so broad JSON filters (e.g., 20–40% selectivity) still benefit from O(limit / selectivity)
       ordered early exit.
    6. Slice `[offset..offset+limit]` in exact index order, reuse any index-covered columns
       directly from the walk tuples, fetch only the remaining `needed_cols` (and any projected
       JSON columns) for those `<= limit` rows via a single `fetch_rows_columns` (enforcing query
       memory budget and cancellation), and preserve exact index order without re-sorting.
  - `EXPLAIN ANALYZE` / `execute_sql_query_with_stats` reports `JsonOrderedTopNScan <ordered_idx> +
    <json_idx> (limit=L, offset=O)`.

- **Part 2 — Multi-index column-primary update & concurrent checkout throughput (`crates/rizzdb-query/src/sql/mod.rs`, `fk.rs`, `crates/rizzdb-txn/src/json_bitmap.rs`, `fts.rs`):**
  - **Column-aware FK update check (`exec_update` + `fk::has_referencing_fks_on_cols`):**
    - `exec_update` previously forced the slow full-row `WriteOp::Update` (`MutationOp::Put`) path
      whenever the target table had ANY outgoing foreign key OR ANY other table referenced it —
      even when the `UPDATE` only modified non-PK, non-FK columns (e.g. `stock`, `price_cents`).
    - Restrict row-level `Update` to updates that actually modify a primary-key column, an outgoing
      FK column (`fk.columns`), or a parent-referenced FK column (`fk.parent_columns`). All other
      updates stay on `txn.update_batch_with` (`WriteOp::Patch` / `MutationOp::Patch`), preserving
      exact FK/CHECK/UNIQUE enforcement while avoiding full-row WAL logging and unnecessary
      secondary-index rebuilds.
  - **Patch column skipping & lock avoidance in `JsonBitmapStore::apply_commit` and
    `FtsStore::apply_commit`:**
    - `JsonBitmapStore::apply_commit` skips `MutationOp::Patch { slots, .. }` whenever `slots` does
      not contain `live.column`, checking BEFORE acquiring `write(&live.inner)` (zero lock
      acquisition inside `CommitSection` on untouched columns!).
    - `FtsStore::apply_commit` similarly checks whether any mutation touches `live.columns` BEFORE
      acquiring `write(&live.inner)`.
    - Throttle periodic full-index `refresh_cached_bytes` scans inside `CommitSection` from every
      16 commits (`(u & 15) == 0`) to every 256 commits (`(u & 255) == 0`) in `LiveJsonBitmap` and
      `LiveFts`, eliminating periodic p99 latency spikes under sustained updates.

## Tests

- SQL integration tests in `crates/rizzdb-query/tests/fast/sql/json_facets.rs`:
  - Ordered-index + JSON-filter Top-N parity tests (`WHERE category_id = 1 AND specs->>'display' =
    'oled' ORDER BY price_cents ASC, id ASC LIMIT 20 [OFFSET O]`, reverse `DESC`, PK order,
    broad-selectivity JSON filter, zero-hit, uncommitted writes, checkpoint + reopen) asserting
    100% parity with full-scan sorting and verifying `EXPLAIN ANALYZE` / stats show
    `JsonOrderedTopNScan`.
- SQL & FK + multi-index `Patch` regression tests:
  - Verify `UPDATE` on a parent table referenced by a child FK (`order_items -> products`) modifying
    a non-FK column (`stock`, `price_cents`) uses `WriteOp::Patch`, leaves FTS/JSON-bitmap/bitmap
    indexes consistent, and still rejects PK/FK-column updates that would violate referential
    integrity (`ON UPDATE RESTRICT`/`CASCADE`).
  - Verify `JsonBitmapStore::apply_commit` skips untouched `Patch` columns while still updating the
    index when the JSON column itself is patched, inserted, or deleted.
- Concurrency & closeout verification:
  - Fresh-subagent adversarial review of the concurrency / FK / commit-path changes (per `MS-0022`
    Protocol), `shuttle_` / `loom_` tests, and `scripts/check-closeout.py --fast`.
  - Release-build verification of `json_attr_filter`, `oltp_product_update_1c`, and 8-client
    concurrent checkout with 100% reconciliation on the 50k/100k/250k workload.

## Outcome

Implemented both optimizations without any schema-, query-, or dataset-specific special cases:

- **Ordered-index + `JsonBitmap` Top-N pushdown (`JsonOrderedTopNScan`):**
  - Added `OrderedTopNPlan`, `resolve_plain_order_cols`, and `try_plan_ordered_json_top_n` in
    `crates/rizzdb-query/src/sql/json_pushdown.rs`, plus index-covered tuple reuse and budgeted
    execution in `crates/rizzdb-query/src/sql/expr_eval.rs` and initial chunk tuning in
    `crates/rizzdb-txn/src/ordered.rs`.
  - Queries matching an ordered secondary index (`eq_prefix + order_cols`, forward or reverse) or
    the primary key alongside a live `JsonBitmap` filter walk the ordered index directly,
    intersecting with the `JsonBitmap` candidate set and stopping as soon as `offset + limit` rows
    are collected. Index-covered columns are reused directly from the walk tuples, fetching only
    uncovered columns for the final `<= limit` rows.
- **Multi-index column-primary updates & concurrent checkout throughput:**
  - Added `fk::has_referencing_fks_on_cols` (`crates/rizzdb-query/src/sql/fk.rs`) and tightened
    `exec_update` (`crates/rizzdb-query/src/sql/mod.rs`) so non-PK, non-FK column updates stay on
    `WriteOp::Patch` / `MutationOp::Patch`, preserving full FK/CHECK/UNIQUE enforcement.
  - Updated `JsonBitmapStore::apply_commit` (`crates/rizzdb-txn/src/json_bitmap.rs`) and
    `FtsStore::apply_commit` (`crates/rizzdb-txn/src/fts.rs`) to skip `MutationOp::Patch` when
    their indexed columns are untouched before acquiring `write(&live.inner)`, and throttled
    `maybe_refresh_cached_bytes` scans from every 16 commits to every 256 commits.
- **Verification:**
  - Added `sql_ordered_index_plus_json_bitmap_top_n_parity` (including covering-index projection
    and non-key `ORDER BY` JSON rejection) and `sql_parent_fk_non_fk_column_update_patch_and_indexes`
    in `crates/rizzdb-query/tests/fast/sql/json_facets.rs`.
  - Independent fresh-subagent adversarial review found 0 defects in the FK/Patch/commit-path
    changes and 5 issues (2 medium, 3 low) in `JsonOrderedTopNScan`, all fixed and re-tested.
  - `scripts/check-closeout.py --fast` passed (1475/1475 tests); `rizzdb-txn` `shuttle_` passed
    (6/6).
  - Containerized release `rizzdb-server` (2g RAM, 2 CPUs, 50k products / 100k orders / 250k items):
    - `json_attr_filter`: **`0.487 ms` p50** (`0.818 ms` p99; down 7.0x from `3.43 ms`, target `< 0.6 ms`).
    - `oltp_checkout_8c`: **`560.0 tx/s` confirmed commits** (`800/800`, `retries=0`, `errors=0`,
      `p99 = 29.180 ms`; up +80% from `311.0 tx/s`, `p99 86.6 ms`, target `>= 480 tx/s`, `p99 < 40 ms`).
    - `oltp_product_update_1c`: **`2.826 ms` p50, `4.265 ms` p99** (`346.4 ops/s`; down 5.1x p99
      from `21.9 ms`, target `p99 < 10 ms`).
    - Post-run reconciliation: `ok=True` (`mismatches=0`); container memory peak `49.9 MiB`.


