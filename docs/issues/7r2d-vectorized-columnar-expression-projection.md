---
id: ISS-7r2d
title: "Vectorized columnar expression projection & aggregation, derived-table flattening, and hardware-bounded dashboard execution"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-7r2d — Vectorized columnar expression projection & aggregation, derived-table flattening, and hardware-bounded dashboard execution

## Goal

On `rizzdb-demo-shop` (`--cpu=1 --memory=512Mi` on Cloud Run), `GET /api/dashboard` after `ISS-bjrs` still takes ~498 ms cold / ~124–420 ms warm on 1 vCPU, and 60–84% of query time disappears into unprofiled `other`. Benchmarking the exact 5 analytical dashboard queries on 1 vCPU (`medium` scale: 40k `orders`, 100k `order_items`, 121k `product_events`, warm, 1 thread) against DuckDB 2.0.1 and SQLite shows:

| Query (`30d`, 1 vCPU) | DuckDB (1t) | SQLite | RizzDB (before) |
|---|---:|---:|---:|
| `ord_sql` (`bkt` + `SUM(CASE)`) | 3.63 ms | 40.70 ms | **54.59 ms** (`other` 51.5 ms, 17.7 MB) |
| `cat_sql` (`order_items ⋈ orders`) | 7.16 ms | 139.28 ms | 12.34 ms |
| `prod_sql` (`order_items ⋈ orders`, Top-10) | 10.41 ms | 137.10 ms | 14.31 ms |
| `funnel_sess` (6× `CASE` + `GROUP BY`) | 22.13 ms | 196.47 ms | **223.04 ms** (`other` 208.4 ms, 12.9 MB) |
| `funnel_user` (`MAX(CASE)` + `GROUP BY`) | 12.91 ms | 130.35 ms | **66.08 ms** (`other` 51.8 ms, 4.7 MB) |
| **Total (5 queries)** | **56.24 ms** | **643.90 ms** | **370.36 ms** (420.5 ms with 7 threads) |

Three root causes drive this gap:
1. `crates/rizzdb-query/src/sql/expr_eval.rs` (`exec_scan_with_exprs`, `exec_agg_from_rows`) materializes the full base `ResultSet` into `Vec<Vec<Value>>` (`to_rows()`), performs linear case-insensitive column-name lookup per row/expression, clones `Value::Text` on every `CASE` branch, aggregates via `HashMap<Vec<Value>, usize>`, and lacks `profile::timer` instrumentation (hiding all work in `other`).
2. `crates/rizzdb-query/src/sql/subquery.rs::pass_through` refuses to flatten simple ungrouped derived tables (`FROM (SELECT ... AS bkt ...) o`) when the outer query has `GROUP BY` / aggregates, causing double materialization.
3. `crates/rizzdb-demo-shop/src/admin.rs::admin_dashboard` spawns 7 concurrent threads unconditionally via `std::thread::scope`, which on 1-vCPU Cloud Run adds CPU context-switching overhead, causes cold block-cache thundering herd across duplicate table scans, inflates Cloud Trace spans 3.6–8×, and multiplies peak per-request memory inside 512 MiB.

When this issue closes:
- `rizzdb-query` evaluates computed expressions (`BinOp`, `Neg`, `Cmp`, `And`/`Or`/`Not`/`IsNull`, `Like`, simple and searched `CASE` with dictionary-compressed LUT fast paths inspired by DuckDB `TryExecuteDictionaryExpression` and DataFusion `LiteralLookupTable`) directly over columnar `ResultBatch`es and streams single-table scans via `exec::run_each` straight into `Aggregator` (`Kernel`/`SparseGroups`/`GroupTable`) without `to_rows()` materialization.
- Both vectorized and fallback paths in `expr_eval.rs` record `profile::timer` (`FilterProject` / `Aggregate` / `Sort`), eliminating opaque `other` time.
- `subquery.rs` flattens simple ungrouped, non-distinct, unlimited derived tables (and single-use CTEs) into outer `GROUP BY`/aggregate/filter/order queries without materializing virtual tables.
- `ShopApp::admin_dashboard` bounds branch concurrency by `std::thread::available_parallelism()` (running sequentially on 1 vCPU while retaining one pinned MVCC snapshot and concurrent execution on multi-core hosts).
- Existing SQL and demo-shop tests pass, new unit/integration tests cover vectorized expressions (including `Dict`, NULL propagation, overflow/div-by-zero, simple/searched `CASE`, `IN`/`OR`, `LIKE`) and derived-table flattening, and 1-vCPU `medium` dashboard latency drops dramatically toward DuckDB.

## Outcome

### Implemented Changes
- **Vectorized columnar expression evaluation & streaming aggregation** (`crates/rizzdb-query/src/sql/vec_expr.rs`, `crates/rizzdb-query/src/sql/mod.rs`, `crates/rizzdb-query/src/sql/expr_eval.rs`):
  - Added `PlainPlan` (`prepare`, `schema`, `stream`) so single-table queries stream batches via `exec::run_each` without double planning or `to_rows()` materialization.
  - Added `CompiledExpr` with one-time `ColRef -> usize` resolution, static `DataType` inference, local CSE deduplication, and `ColumnVec::Dict` LUT fast paths (`dict_match_lut` / `dict_apply_lut`, guarding NULL slots in empty dictionaries) for `=`, `IN`/`OR` (`InTextLits`, `InIntLits`), `LIKE` (`LikeConst`), `CaseTextToIntLut`, `CaseSimple`, and searched `CaseCond` (preserving short-circuit semantics for fallible branches like division by zero).
  - Wired `try_exec_scan_vectorized` and `try_exec_agg_vectorized` to stream evaluated columns directly into `Aggregator::fold_all` with `ORDER BY`/`LIMIT` pushed into `Aggregator` and direct columnar `ResultSet` construction.
  - Added `profile::timer(Phase::FilterProject)` / `Phase::Aggregate` and `Counter::AggregateRows` across both vectorized and row-fallback paths in `expr_eval.rs`.
- **Derived-table and single-use CTE flattening** (`crates/rizzdb-query/src/sql/subquery.rs`):
  - Added `flatten_derived_select` and `rewrite_outer_expr` in `exec_in_virtual` right after `pass_through`, flattening simple ungrouped, non-distinct, unlimited derived tables and single-use CTEs into outer `GROUP BY`/`HAVING`/aggregate/`ORDER BY`/`LIMIT`/`DISTINCT` queries without virtual-table materialization.
- **Hardware-bounded dashboard concurrency** (`crates/rizzdb-demo-shop/src/admin.rs`):
  - Bounded `ShopApp::admin_dashboard` concurrency by `std::thread::available_parallelism()`: runs all branches sequentially on 1-vCPU hosts (such as Cloud Run `--cpu=1 --memory=512Mi`) over one pinned MVCC snapshot, and groups same-table scans (`cat`+`prod`, `fsess`+`fuser`) sequentially per worker across 3 parallel workers on multi-core hosts.
- **Tests**:
  - Added `crates/rizzdb-query/tests/sql.rs::vectorized_expr_case_dict_and_derived_flattening` (covering `Dict` encoding, derived-table flattening via `EXPLAIN ANALYZE`, `CaseTextToIntLut`, `IN`, `NOT LIKE`, searched `CASE` short-circuiting, all-NULL `Dict` safety, division-by-zero error propagation, and single-use CTE flattening under `GROUP BY`/`HAVING`/`ORDER BY`/`LIMIT`).
  - Extended `crates/rizzdb-demo-shop/tests/admin_lifecycle.rs` to assert `ord_trace["plan"]` flattens directly onto `orders` / `idx_orders_created_at`.

### Benchmark Results (`medium` scale, 1 vCPU via `taskset -c 0`, release, warm)
- End-to-end `GET /api/dashboard` (`window=30d`): **420.5 ms → 136.5 ms** (**3.08× faster**).
- Total `other` phase time across all 9 dashboard queries: **>311 ms (84%) → ~3 ms (<2%)**.

| Query (`30d`, 1 vCPU) | DuckDB 2.0.1 (1t) | RizzDB before (isolated / dashboard) | RizzDB after |
|---|---:|---:|---:|
| `ord_sql` (`bkt` + `SUM(CASE)`) | 3.63 ms | 54.59 ms / 203.8 ms (`other` 51.5 ms, 17.7 MB) | **4.43 ms** (`other` ~0 ms, **9.6 KB**) |
| `funnel_sess_sql` (6× `CASE` + `GROUP BY`) | 22.13 ms | 223.04 ms / 406.4 ms (`other` 208.4 ms, 12.9 MB) | **54.3 ms** (`other` 3.0 ms, 4.8 MB; remaining ~30 ms is high-cardinality `Text` `GROUP BY`, tracked in `ISS-0146`) |
| `funnel_user_sql` (`MAX(CASE)` + `GROUP BY`) | 12.91 ms | 66.08 ms / 239.0 ms (`other` 51.8 ms, 4.7 MB) | **24.2 ms** (`other` 0.2 ms, 1.5 MB) |

- For `window=7d` on 1 vCPU: `ord_sql` dropped from **14.67 ms** (77.0 ms dashboard) to **5.43–5.67 ms** (2.2 KB mem); `funnel_sess_sql` dropped from **47.59 ms** (108.9 ms dashboard) to **18.55 ms** (matching DuckDB 1t at **18.40 ms**); `funnel_user_sql` dropped from **20.37 ms** (80.3 ms dashboard) to **13.91–16.00 ms** (DuckDB 1t: 11.02 ms).

### Verification
- `cargo fmt --all --check`: passed.
- `cargo xtask check-disallowed`: passed.
- `cargo clippy --workspace --all-targets -- -D warnings`, `--lib --bins -- -D warnings`, and `--all-targets --release -- -D warnings`: all passed (0 warnings).
- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` and `--all-features`: both passed.
- `cargo test --doc --workspace`: passed (3/3).
- `cargo nextest run --workspace --profile ci`: passed (1528/1528).
- `RIZZDB_STORAGE=column cargo nextest run -p rizzdb-query -p rizzdb -p rizzdb-demo-shop --profile ci`: passed (229/229).
- `RIZZDB_LSM_TINY=1` across `-p rizzdb-query -p rizzdb -p rizzdb-demo-shop`: all 229/229 passed (220 under `--profile ci` + the 9 slow seed/demo tests without the 15s timeout).
- `cargo nextest run --workspace --release --profile differentials`: passed (133/133).
- `scripts/check-bench-plain.py`: passed (13/13 commands, `testing: off`).
- Standalone per-crate `cargo check -p <crate> --all-targets` (`rizzdb-base`, `rizzdb-index`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-model`): all passed.
- `loom` tests were not re-run because `rizzdb-txn`, `rizzdb-lsm`, and `rizzdb-index` were not modified.
- No ADR or `README.md` update required (internal execution optimization within ADR-0009/ADR-0021; no on-disk, wire, SQL/DDL contract, or crate-boundary change).
