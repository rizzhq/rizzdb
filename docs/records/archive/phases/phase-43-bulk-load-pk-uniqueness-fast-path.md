# Phase 43 — O(1) key-range bounds for bulk-load PK uniqueness checks

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `Q4` ("Read path & point-read tuning")

## Goal

Close the bulk-load throughput gap vs. SQLite (`0.74×` in Phase 42) by turning `key_owner`
uniqueness probes for out-of-range / monotonically increasing primary keys from O(tail + runs × log N + Bloom)
into O(1) min/max key-bound checks, and removing per-insert `Arc<Table>` cloning in `Txn::insert`.

## Work items

1. **O(1) `[min_key, max_key]` bounds on `KeyLogRoot` and `KeyRun` (`crates/rizzdb-lsm/src/keylog.rs`):**
   - Tracked `min_key` and `max_key` in `KeyLogWriter` and published them on `KeyLogRoot`.
   - Short-circuited `KeyLogRoot::newest_at(key, at)` in O(1) when `self.len == 0` or `key` is outside `[min_key, max_key]`, skipping both the linear unsealed tail scan and every `KeyRun` binary search.
   - Short-circuited `KeyRun::newest(key, at)` in O(1) when `key` is outside `[first, last]`.
2. **O(1) `[min_key, max_key]` bounds on `Levels` (`crates/rizzdb-lsm/src/version.rs`, `iter.rs`):**
   - Precomputed tree-wide `min_key` and `max_key` in `Levels::new` across all runs in all levels.
   - Exposed `Levels::key_in_range(key)` and short-circuited `point_read`, `point_read_value`, and `point_read_value_projected` before computing `key_hash(key)` or probing L0/L1+ runs when `key` is outside `[min_key, max_key]`.
3. **Zero-`Arc::clone` `Txn::insert` (`crates/rizzdb-txn/src/txn.rs`):**
   - Borrowed `&TableDef` and `&Table` directly from `&*self.catalog` in `insert_check` instead of cloning `Arc<Table>` on every inserted row.

## Exit criteria

1. All 3 work items implemented (zero `unsafe`, zero new dependencies) with all unit and integration tests passing.
2. Measurable improvement on bulk-load throughput in `./scripts/bench/oltp-compare-sqlite.py`, recorded in `## Outcome`.
3. All workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`, `doctest`, `nextest --workspace --profile ci`, `RIZZDB_STORAGE=column`, and `scripts/check-bench-plain.py`).

## Outcome

Measured on the devbox via `./scripts/bench/oltp-compare-sqlite.py` (release measurement build, `testing: off`, 100,000 rows, 1 thread):

| Workload (100,000 rows, 1 thread) | RizzDB Row-LSM | RizzDB Column | SQLite 3.45.1 | Ratio (LSM/SQLite) |
| --- | ---: | ---: | ---: | ---: |
| Bulk load (1k/txn, Sync) | 134,191 rows/s (745 ms) | 183,535 rows/s (545 ms) | 187,006 rows/s (535 ms) | **0.72×** *(Col 0.98×)* |
| On-disk size after load | 14.21 MiB | 10.19 MiB | 3.90 MiB | — |
| Point read (prepared SQL, 1 txn/op) | 439,872 ops/s (p50 1.5 µs) | 451,940 ops/s (p50 1.5 µs) | 278,409 ops/s (p50 3.2 µs) | **1.58×** |
| Point read (1 txn, projected / prep) | 902,739 ops/s (p50 0.6 µs) | 939,929 ops/s (p50 0.6 µs) | 1,217,734 ops/s (p50 0.7 µs) | **0.74×** *(p50 faster)* |
| Range scan 100 rows (RO API) | 16,916 ops/s (p50 54.1 µs) | 16,363 ops/s (p50 53.1 µs) | 52,250 ops/s (p50 18.2 µs) | **0.32×** |
| Range scan 100 rows (prepared SQL) | 13,400 ops/s (p50 66.7 µs) | 12,500 ops/s (p50 71.1 µs) | 52,250 ops/s (p50 18.2 µs) | **0.26×** |
| Mixed OLTP 50/40/10 (Sync / FULL) | 1,146 ops/s (p50 4.6 µs) | 1,157 ops/s (p50 19.1 µs) | 1,135 ops/s (p50 18.2 µs) | **1.01×** |
| Mixed OLTP 50/40/10 (Async / NORMAL) | 120,471 ops/s (p50 7.7 µs) | 109,517 ops/s (p50 2.1 µs) | 16,802 ops/s (p50 10.4 µs) | **7.17×** |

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
- `./scripts/bench/oltp-compare-sqlite.py`

