---
id: ISS-0173
title: "Push down filtered PK and equality-prefixed ORDER BY LIMIT and remove the 1024 LIMIT cliff"
status: done
priority: P0
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0173 — Push down filtered PK and equality-prefixed ORDER BY LIMIT and remove the 1024 LIMIT cliff

## Goal

Three planner gaps in `ORDER BY ... LIMIT` pushdown cause bounded top-N queries on large tables to materialize and sort hundreds of thousands of rows — exhausting the 128 MiB query memory budget (`503 MemoryBudgetExceeded`) or regressing >100× in latency:

1. **Filtered primary-key `ORDER BY <pk> ... LIMIT n` (`WHERE col = v ORDER BY pk ASC/DESC LIMIT n`):** `pk_range` returns `None` when there is no leading-PK filter and `pk_keep_of` returns `IndexKeep::All` because of the non-PK filter. The planner then selects `BitmapScan`, materializing all matching rows (e.g. 189,878 rows / 139 MiB → `503` on a 1M-row table) instead of using `Scan::RowRange` with the existing chunked `scan_range_filter_limit` + bitmap prefilter (`< 1 ms`, `< 1 MiB`).
2. **Equality-prefixed `ORDER BY` on ordered indexes (`WHERE a = v ORDER BY a ASC, b ASC LIMIT n` on index `(a, b)`):** `match_ordered_direction` matches `ORDER BY` starting strictly at `cols[m..]` without stripping leading `ORDER BY` columns already pinned to a constant by the equality prefix `cols[0..m]`. As a result, `WHERE stock = 0 ORDER BY stock ASC, id ASC LIMIT 26` misses `idx_products_stock (stock, id)` and falls back to a 1M-row `TableColumnsScan` + 100k-row sort (`93 ms`), whereas `WHERE stock <= 10 ORDER BY stock ASC, id ASC LIMIT 26` takes `0.51 ms`.
3. **Hardcoded `limit <= 1024` cliff in `ordered_scan` (`matches_order_limit`):** Any filtered ordered `ORDER BY ... LIMIT n` (including `LIMIT k OFFSET o` where `k + o > 1024`, e.g. `page=100` → `limit = 2400`) loses `matches_order_limit`, causing the planner to switch from bounded `OrderedIndex` early-stop to an unbounded `BitmapScan` that materializes all ~170k–190k matching rows (`250 MiB` → `503`).

When this issue closes:
- Filtered `ORDER BY <pk> ... LIMIT n` selects `Scan::RowRange` (executing via `scan_range_filter_limit` with bitmap prefilter) whenever the estimated early-stop key-tree walk is cheaper than materializing the filtered candidate set, while sparse filters (`candidates` small or very low selectivity) continue to use `BitmapScan`.
- Ordered-index `ORDER BY` matching strips leading `ORDER BY` columns pinned by the non-`Float64` equality prefix `cols[0..m]` in `keep_of`, `keep_of_in`, `ordered_scan`, and `ordered_filter_limit_match`, so equality-prefixed `ORDER BY` pushes down `IndexKeep::First`/`Last` and chunked `index_range_filter_limit`.
- Filtered `ORDER BY ... LIMIT n` on ordered indexes and primary keys replaces the hardcoded `n <= 1024` cutoff with a cost-aware bound against estimated candidate counts (up to a generous cap), preventing deep-offset pagination from falling off a cliff into unbounded full-set `BitmapScan` materialization.

## Behavior

- **Equality-prefix stripping for ordered indexes (`crates/rizzdb-query/src/plan.rs`, `exec.rs`):**
  - Introduce a helper `match_ordered_order(def, index, m, order) -> Option<(bool, Range<usize>)>` that skips any `order` items whose column appears in the equality-pinned prefix `cols[0..m]` (provided those equality-pinned columns are not `Float64`), and matches the remaining non-empty suffix against `cols[m..]` via `match_ordered_direction`.
  - When all `order` columns are pinned in `cols[0..m]` (empty remaining suffix), return `None` so deterministic `RowId` tie-breaking preserves snapshot equivalence without unbounded tie widening.
  - Use this helper uniformly in `keep_of`, `ordered_scan` (`matches_order_limit`), `keep_of_in`, `ordered_scan` (`in_matches_order_limit`), and `exec::ordered_filter_limit_match`.
- **Filtered PK `ORDER BY <pk> ... LIMIT n` (`crates/rizzdb-query/src/plan.rs`):**
  - When `bound` is non-aggregate with `limit = Some(n)` and `order_by` matches `match_pk_order(def, &lower, &upper, &order)` (with non-`Float64` PK columns), `pk_range` can return a `Scan::RowRange { range: KeyRange::all(), keep: IndexKeep::All }` candidate, or `plan_bound` evaluates it as a bounded PK early-stop candidate.
  - Compare the PK early-stop walk cost against `select_bitmap` / `ordered_scan`:
    - If an ordered index already bounds the query with a narrower equality/range prefix (`m > 0 || ranged`), keep the ordered index.
    - If a `BitmapScan` covers the filter with estimated `candidates` out of `rows`, prefer PK `RowRange` (`scan_range_filter_limit`) when `n < candidates` and expected walked keys `expected_walk = n * rows / max(candidates, 1)` is cheaper than materializing all `candidates` rows (e.g. `expected_walk <= candidates.saturating_mul(8)` and `n <= MAX_FILTER_LIMIT_PUSH`). For sparse filters (e.g. 5 matches out of 1M rows), `BitmapScan` still wins.
    - When no bitmap estimate exists (e.g. non-indexed residual filter on a large table with `ORDER BY pk LIMIT n`), allow `RowRange` early-stop for moderate `n` (matching the existing `matches_order_limit` behavior).
- **Cost-aware `LIMIT` bound replacing `n <= 1024` (`crates/rizzdb-query/src/plan.rs`):**
  - Raise the early-stop `matches_order_limit` limit ceiling from `1024` to `16_384` (and gate filtered ordered-index early-stop when a bitmap estimate is available so that `ordered_scan` only claims `bounded = true` when `n` is materially smaller than the bitmap's estimated candidates and expected walk is bounded, preventing sparse-filter regressions while avoiding OOM on deep pagination like `LIMIT 24 OFFSET 2376`).

## Tests

- Unit and SQL integration tests in `crates/rizzdb-query/tests/sql.rs` (on synthetic non-demo schemas):
  - `WHERE a = 0 ORDER BY a ASC, b ASC LIMIT 5` and `ORDER BY a DESC, b ASC LIMIT 5` on ordered index `(a, b)` choose `OrderedIndex ... keep=first(5)` with `rows_fetched = 5` and exact result equivalence with reference scan (including with uncommitted inserts/updates/deletes and `Float64` safety).
  - `WHERE a = 0 AND c = 1 ORDER BY a ASC, b DESC LIMIT 5` on `(a, b)` uses `OrderedIndex` early-stop (`index_range_filter_limit`).
  - `WHERE cat = 1 ORDER BY id ASC LIMIT 10` and `ORDER BY id DESC LIMIT 10` on a table with a bitmap index on `cat` choose `RowRangeScan` when `cat = 1` is dense (verifying bounded `rows_fetched` and small memory), and still choose `BitmapScan` when a filter is very sparse (e.g. 5 matching rows out of 10k).
  - Deep pagination `WHERE cat = 1 AND active = true ORDER BY score DESC, id DESC LIMIT 20 OFFSET 1500` (`limit = 1520 > 1024`) stays on `OrderedIndex` early-stop instead of switching to unbounded `BitmapScan` and stays well within a tight `QueryMemoryPool` budget.
  - Regression checks across `ci` profile, `differentials`, and live 1M-row `rizzdb-demo-shop` re-measurement.

## Outcome

Implemented all three `ORDER BY ... LIMIT` pushdown fixes in `crates/rizzdb-query/src/plan.rs` and `crates/rizzdb-query/src/exec.rs`:

- Added `match_ordered_order` and `match_ordered_order_pinned` to strip `ORDER BY` columns already pinned to constants by non-`Float64` equality prefixes (`cols[0..m]`) and match the remaining non-empty suffix against `cols[m..]`, wired uniformly into `keep_of`, `keep_of_in`, `ordered_scan`, and `exec::ordered_filter_limit_match`.
- Added `pk_filter_limit_scan` and wired it into `plan_bound` so filtered `ORDER BY <pk> ... LIMIT n` uses `Scan::RowRange` (chunked `scan_range_filter_limit` with bitmap prefilter) when the estimated early-stop key-tree walk (`n * rows / candidates`) is cheaper than full `BitmapScan` materialization, while sparse filters stay on `BitmapScan`.
- Raised `MAX_FILTER_LIMIT_PUSH` from `1024` to `16_384` and added a sparse-bitmap guard in `plan_bound` when `bitmap_candidates <= limit`.
- Lowered `HISTORY_REFS` in `tools/xtask/src/refs.rs` from `3358` to `3355` after removing three legacy `Phase N`/`ISS-NNNN` comment references in `plan.rs`.
- Added integration test `filtered_pk_equality_prefix_and_deep_limit_order_pushdown` in `crates/rizzdb-query/tests/sql.rs` covering dense vs. sparse filtered PK pushdown, equality-prefixed ordered `ORDER BY ... LIMIT`, deep pagination (`LIMIT 10 OFFSET 1500` under a tight `QueryMemoryPool`), `Float64` guard, and uncommitted transaction overlay.

Live 1M-product JSON-specs `rizzdb-demo-shop` re-measurement (before on `f0704bb` vs. after):
- `GET /api/products?category=1&sort=-id&limit=24`: `2,912 ms` (`503 MemoryBudgetExceeded`) → `17.02 ms` (`200 OK`, `171×` faster).
- `GET /api/products?category=1&sort=id&limit=24`: `2,351 ms` (`503 MemoryBudgetExceeded`) → `17.30 ms` (`200 OK`, `136×` faster).
- `GET /api/products?category=1&page=100&limit=24`: `2,360 ms` (`503 MemoryBudgetExceeded`) → `127.93 ms` (`200 OK`, `18×` faster).
- `GET /api/products?view=table&category_id=1&limit=25`: `796 ms` → `9.34 ms` (`85×` faster).
- `GET /api/products?view=table&stock=out&limit=25`: `109 ms` → `9.78 ms` (`11×` faster).
- Scenario HTTP errors: `3` → `0`; peak RSS: `952 MiB` → `563 MiB`.

Verification: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (default & `--all-features`), `scripts/records.py check`, `cargo nextest run --workspace --profile ci` (1511 passed), `cargo test --doc --workspace`, `cargo nextest run --workspace --release --profile differentials` (133 passed), `scripts/check-bench-plain.py` (13 ok), per-crate checks, `RIZZDB_STORAGE=column` and `RIZZDB_LSM_TINY=1` on `rizzdb-query` (174 passed each). Loom tests not re-run (no edits to `rizzdb-txn`, `rizzdb-lsm`, or `rizzdb-index`).

