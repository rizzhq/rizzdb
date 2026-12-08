---
id: ISS-6bw1
title: "Coalesce multi-chunk point reads, add 1-key Text/Int64 hash aggregation fast paths, and remove redundant session_id LIKE filters"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-6bw1 — Coalesce multi-chunk point reads, add 1-key Text/Int64 hash aggregation fast paths, and remove redundant session_id LIKE filters

## Goal

Following `ISS-7r2d`, live Cloud Run traces (`GET /api/dashboard`, 1M products, ~92 ms cold / ~50 ms warm) and local `medium` profiling reveal four remaining bottlenecks across `rizzdb-lsm`, `rizzdb-query`, and `rizzdb-demo-shop`:

1. **Cold multi-chunk point reads (`products WHERE id IN (10)`: 54.9 ms on Cloud Run — 49.2 ms `file_read` + 5.61 ms `point_read`):**
   - `coalesce_chunk_ranges` in `crates/rizzdb-lsm/src/run/fetch.rs` caps total coalesced span at `COALESCE_SPAN = 64 KiB` instead of capping the skipped gap between adjacent requested chunks. In 2 MiB row groups, adjacent text chunks like `sku` and `name` each exceed 64 KiB, preventing coalescing and turning ~10 row-group reads into ~50–60 separate cold `pread`s.
   - `ValueChunk::full_zoned` (`check_all` in `crates/rizzdb-lsm/src/encoding.rs`) calls `FsstTable::decompress_into`, which truncates and zero-fills `cur_buf` on every row (plus clones `min_buf`/`max_buf` on updates) when validating cold FSST chunks.
2. **High-cardinality 1-key `Text` and wide-span `Int64` `GROUP BY` (`funnel_sess`: 18.6 ms `aggregate` out of 33 ms warm):**
   - `Aggregator::dense_group_of_whole` in `crates/rizzdb-query/src/aggregate.rs` only handles `Dict` and narrow-span `Int64` (`<= 65,536`); 1-key `ColumnVec::Text` and wide-span `Int64` (e.g., `GROUP BY user_id` / `product_id` on 1M rows with `MIN`/`MAX`) fall back to `fold_rows` with per-batch `(0..n)` allocation, generic `slots_same`, and indirect per-row accumulation.
   - `dict_group_of_whole` allocates `vec![Value::Text(...)]` per unique dictionary code via `group_index`.
   - `colscan/group.rs` (`select_text` / `select_text_candidates`) materializes plain `ColumnVec::Text` when filtering `DictText` chunks, discarding dictionary encoding for downstream `GROUP BY` and `vec_expr`.
3. **Redundant `session_id != '' AND session_id NOT LIKE 'order_%'` filters in `rizzdb-demo-shop` (`admin.rs`):**
   - Fulfillment events (`order_{id}`) always carry `user_id = 0` and non-funnel `event_type`s (`order_packed`/`order_shipped`/etc.), and `track_product_event` normalizes empty `session_id` to `"anon"`.
   - Yet `funnel_user_sql` and `admin_list_customers` (`WHERE user_id > 0`) still include `session_id != '' AND session_id NOT LIKE 'order_%'`, forcing full scans and FSST decompression of `session_id` even though the column is neither selected nor grouped (15.67 ms vs 6.39 ms on `medium` for `funnel_user_sql`). `funnel_sess_sql` also carries the redundant filter.
4. **Imbalanced multi-core worker grouping in `ShopApp::admin_dashboard`:**
   - Worker 1 finishes in ~12 ms while Worker 2 (`cat` + `prod` + `products IN (10)`) takes ~82 ms cold and Worker 3 (`fsess` + `fuser`) takes ~91 ms cold.

When this issue closes:
- `coalesce_chunk_ranges` (and `scan_chunks`) coalesces adjacent/near-adjacent chunks whose skipped gap is `<= COALESCE_SPAN` (64 KiB) up to `COALESCE_MAX_SPAN` (512 KiB) while preserving `span <= 4 * needed + 4096` and existing distant-chunk split behavior.
- `ValueChunk::check_all` uses `FsstTable::decompress_slice` and buffer reuse without weakening any G6–G13 validation rule (ADR-0034).
- `colscan` preserves `ColumnVec::Dict` when `select_text` / `select_text_candidates` filters a `DictText` chunk.
- `Aggregator` provides whole-batch 1-key `Text` and wide-span `Int64` hash-group fast paths (with consecutive-key shortcut, 64-way `GroupTable::touch`, zero `Vec<Value>` allocation, and whole-batch typed accumulation), and zero-allocation text insertion in `dict_group_of_whole`.
- Redundant `session_id != '' AND session_id NOT LIKE 'order_%'` predicates are removed from `funnel_sess_sql`, `funnel_user_sql`, and `admin_list_customers` in `admin.rs`, and multi-core dashboard workers are balanced.
- New unit/integration tests cover gap-based large-chunk coalescing, `DictText` preservation through `LIKE` filters, 1-key `Text` and wide-span `Int64` hash aggregation (with NULLs, repeated keys, and overflow/extremes), and all workspace checks pass.

## Outcome

### Implemented Changes
- **Gap-based multi-chunk coalescing & FSST validation speedup** (`crates/rizzdb-lsm/src/run/fetch.rs`, `crates/rizzdb-lsm/src/encoding.rs`):
  - Updated `coalesce_chunk_ranges` and `scan_chunks` to bound the skipped gap between adjacent requested chunks by `COALESCE_SPAN` (64 KiB) while allowing combined coalesced spans up to `COALESCE_MAX_SPAN` (512 KiB) under `span <= 4 * needed + 4096`. Adjacent large chunks (such as `sku` and `name` in 2 MiB row groups) now coalesce into a single `pread` per row group instead of splitting into dozens of separate reads, while distant chunks separated by unwanted gaps > 64 KiB remain split.
  - Replaced `FsstTable::decompress_into` (which truncated and zero-filled `cur_buf` on every row) with `FsstTable::decompress_slice` and reused `min_buf`/`max_buf`/`prev_buf` buffers in `ValueChunk::check_all` (`Data::Fsst` and FSST `Data::DictText`) and `ValueChunk::select_text`, preserving all ADR-0034 G6–G13 checks.
- **Dictionary preservation across `LIKE`/`NOT LIKE` filters** (`crates/rizzdb-lsm/src/encoding.rs`, `crates/rizzdb-lsm/src/colscan/group.rs`):
  - Added `ValueChunk::select_text_codes` and `ValueChunk::select_text_candidates_codes` and wired `colscan/group.rs` to keep `ColumnVec::Dict` intact when filtering `DictText`/`DictFsst` chunks via `LIKE`/`NOT LIKE`.
- **Whole-batch 1-key `Text` and wide-span `Int64` hash aggregation** (`crates/rizzdb-core/src/batch.rs`, `crates/rizzdb-query/src/kernels.rs`, `crates/rizzdb-query/src/aggregate.rs`):
  - Added `Column::push_arc_str` and single-column `single_text_key_hash` / `single_i64_key_hash` / `single_null_key_hash` helpers matching `key_hash` bit-for-bit.
  - Added `Aggregator::text_group_of_whole`, `Aggregator::int_hash_group_of_whole`, and zero-allocation `find_or_insert_text` / `find_or_insert_i64` / `find_or_insert_null` (with consecutive-key repeat shortcut and 64-way stack-buffered `GroupTable::touch` prefetching), feeding directly into `fold_whole_grouped`'s typed whole-batch accumulators, and updated `dict_group_of_whole` and `int_group_of_whole` to avoid `Vec<Value>` allocations.
- **Demo-shop query cleanup & hardware-matched worker pool** (`crates/rizzdb-demo-shop/src/admin.rs`):
  - Removed redundant `session_id != '' AND session_id NOT LIKE 'order_%'` predicates from `funnel_sess_sql`, `funnel_user_sql`, and `admin_list_customers` (`order_*` fulfillment events always have `user_id = 0` and non-funnel `event_type`s excluded by `max_stage >= 0`, and `track_product_event` normalizes blank `session_id` to `"anon"`).
  - Matched `admin_dashboard` worker count to `available_parallelism().min(3)`: 1 sequential worker on 1 vCPU, 2 balanced workers on 2 vCPUs, and 3 balanced workers on >=3 vCPUs (running `prod` + `products IN (...)` immediately at t=0 and moving `cat` behind `ord`).
- **Tests**:
  - Added `crates/rizzdb-lsm/tests/row_groups.rs::chunks_coalesces_adjacent_large_chunks_past_gap_limit`.
  - Extended `crates/rizzdb-lsm/src/encoding/tests.rs::select_text_equals_decode_then_filter` to assert `select_text_codes` and `select_text_candidates_codes` preserve `ColumnVec::Dict`.
  - Added `crates/rizzdb-query/tests/sql.rs::high_cardinality_text_and_wide_int_group_by_with_nulls_and_repeats` covering 64-row chunk-boundary NULLs, consecutive repeats, wide-span `Int64`, and `DictText` `LIKE` → `GROUP BY`.

### Benchmark Results (`medium` scale, release, warm `window=30d`)
- **1-vCPU (`taskset -c 0`) `/api/dashboard?window=30d`:** **136.5 ms → 77.56 ms** (**1.76× faster** on top of `ISS-7r2d`; **5.42× faster** than the 420.5 ms baseline; within 1.38× of DuckDB 2.0.1's 56.24 ms across all 5 analytical queries plus 4 OLTP/facet queries):
  - `ord_sql`: **4.43 ms → 3.78 ms** (DuckDB 1t: 3.63 ms).
  - `funnel_sess_sql`: **54.3 ms → 33.92 ms** (`agg` 30.2 → 20.93 ms, `scan` 14.4 → 8.41 ms, `filter_project` 6.5 → 1.91 ms).
  - `funnel_user_sql`: **24.2 ms → 6.19 ms** (**3.91× faster**; `scan` 16.8 → 2.83 ms, `agg` 4.4 → 2.63 ms, `filter_project` 2.6 → 0.44 ms).
- **2-vCPU `/api/dashboard?window=30d` (warm):** **75.12 ms → 59.08 ms**.

### Verification
- `cargo fmt --all --check`: passed.
- `cargo xtask check-disallowed`: passed.
- `cargo clippy --workspace --all-targets -- -D warnings`, `--lib --bins -- -D warnings`, and `--all-targets --release -- -D warnings`: all passed (0 warnings).
- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` and `--all-features`: both passed.
- `cargo test --doc --workspace`: passed (3/3).
- `cargo nextest run --workspace --profile ci`: passed (1533/1533).
- `RIZZDB_STORAGE=column` across `-p rizzdb-lsm -p rizzdb-query -p rizzdb -p rizzdb-demo-shop --profile ci`: passed (387/387).
- `RIZZDB_LSM_TINY=1` across `-p rizzdb-lsm -p rizzdb-query -p rizzdb -p rizzdb-demo-shop` (non-slow/non-diff): passed (394/394).
- `cargo nextest run --workspace --release --profile differentials`: passed (133/133).
- `RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p rizzdb-lsm --release --lib loom_`: passed (3/3; `rizzdb-txn` and `rizzdb-index` were not modified).
- `scripts/check-bench-plain.py`: passed (13/13 commands, `testing: off`).
- Standalone per-crate `cargo check -p <crate> --all-targets` (`rizzdb-base`, `rizzdb-index`, `rizzdb-log`, `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-model`): all passed.
- No ADR or `README.md` update required (local execution, read-coalescing, and query optimizations within existing ADR-0009/ADR-0034 contracts).

