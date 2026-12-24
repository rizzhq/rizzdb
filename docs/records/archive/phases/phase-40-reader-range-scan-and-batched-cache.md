# Phase 40 — Batched `RowCache` range lookups and `PreparedSql` PK range-scan fast path

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `Q4` ("Read path & point-read tuning")

## Goal

Further reduce short primary-key range-scan latency on both the Rust API (`Txn`/`Reader::scan_range`)
and prepared SQL (`SELECT <cols> FROM <table> WHERE <pk> >= $1 AND <pk> < $2 [ORDER BY <pk> [ASC]] [LIMIT N]`),
bringing RizzDB closer to SQLite's B-tree leaf scan without changing the on-disk format or
polluting `RowCache` LRU order.

## Work items

1. **Shard-batched, scan-resistant `RowCache::get_batch` (`crates/rizzdb-txn/src/lsm/row_cache.rs`, `read.rs`):**
   - Added `Shard::get_no_lru` and `RowCache::get_batch` which groups lookup keys by shard (stack `[usize; 16]` histogram + single index buffer, zero per-shard `Vec` allocations), locks each touched shard at most once, and reads cached `(RowId, Row)` entries without mutating LRU order (strictly scan-resistant).
   - Updated `LsmAuthority::key_chunk` to collect walked keys into a single flat byte arena (`Vec<u8>`) + `(start, len, seq)` descriptors and satisfy hits via one `RowCache::get_batch` call instead of `N` per-key mutex acquisitions.
2. **Tightened `RunCursor` / `Block` inner loop (`crates/rizzdb-lsm/src/run/cursor.rs`, `run/block.rs`):**
   - Inlined hot `Block` accessors (`len`, `is_empty`, `key`, `ts`, `is_eager`) and `RunCursor::entry`, and skipped redundant `OnceCell` reset + `check_value()` on already-validated `Values::Eager` blocks in `RunCursor::advance`.
3. **`PreparedSql` PK range-scan fast path (`crates/rizzdb-query/src/sql/mod.rs`):**
   - Pre-analyzed single-table `SELECT <cols> FROM <table> WHERE <pk> <lo_op> <arg> [AND <pk> <hi_op> <arg>] [ORDER BY <pk> [ASC]] [LIMIT <lit>]` (no joins or grouping) at `prepare_sql` time.
   - Executed directly via `reader.scan_range(table_id, &KeyRange { lower, upper })` (skipping binder, optimizer, planner, and `LogicalPlan`) and projected directly into `ResultSet`; in `PreparedSql::execute`, uses `engine.begin_read_only()`.

## Exit criteria

1. All 3 work items implemented (zero `unsafe`, zero new dependencies) with unit and integration tests covering `RowCache::get_batch`, MVCC snapshot isolation on range scans, and `PreparedSql` PK range queries (bounds, `LIMIT`, `ORDER BY`, empty ranges, `NULL` bounds, type mismatches, non-PK / `DESC` fallback).
2. Measurable speedup on 100-row range scans (both `Txn::scan_range` and `PreparedSql` `WHERE id >= $1 AND id < $2`) recorded in `## Outcome`.
3. All workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`, `doctest`, `nextest --workspace --profile ci`, `RIZZDB_STORAGE=column`, and `scripts/check-bench-plain.py`).

## Outcome

Measured on the devbox release OLTP benchmark (`100k` rows, 1 thread, `oltp-compare`, `10k` random 100-row range scans):

| Workload | Baseline (pre-P36) | Phase 39 | **Phase 40** | Speedup vs. Baseline |
| --- | ---: | ---: | ---: | ---: |
| Row-LSM: 100-row `scan_range` (Txn API) | 2 458 ops/s (p50 204.6 µs) | 9 411 ops/s (p50 94.8 µs) | **11 752 ops/s (p50 76.9 µs)** | **4.78×** |
| Row-LSM: 100-row `scan_range` (RO API) | — | — | **12 046 ops/s (p50 75.7 µs)** | **4.90×** |
| Row-LSM: 100-row `PreparedSql` (`SELECT *`) | — | — | **7 961 ops/s (p50 116.5 µs)** | — |
| Column-primary: 100-row `scan_range` (Txn API) | 2 397 ops/s (p50 247.8 µs) | 9 477 ops/s (p50 94.4 µs) | **11 451 ops/s (p50 78.5 µs)** | **4.78×** |
| Column-primary: 100-row `scan_range` (RO API) | — | — | **11 665 ops/s (p50 78.2 µs)** | **4.87×** |
| Column-primary: 100-row `PreparedSql` (`SELECT *`) | — | — | **7 543 ops/s (p50 121.5 µs)** | — |

Point reads (`2d` prepared SQL 287–294k ops/s, p50 2.2 µs) and mixed OLTP (`4a` Sync 920–926 ops/s, `4b` Async 93.7–94.8k ops/s) remain strong with no regressions.

**Verification (local checks only):**
- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo clippy --workspace --lib --bins -- -D warnings`
- `cargo xtask check-disallowed`
- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`
- `cargo test --doc --workspace`
- `cargo nextest run --workspace --profile ci`
- `RIZZDB_STORAGE=column cargo nextest run -p rizzdb --profile ci`
- `scripts/check-bench-plain.py`

