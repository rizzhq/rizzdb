# Phase 42 — Zero-clone `Txn::get_by_pk_projected` and direct-to-`ResultBatch` `PreparedSql` fast paths

- **Status:** Closed (2026-12-01; local checks only)
- **Roadmap item:** [docs/roadmap.md](../../roadmap.md), `Q4` ("Read path & point-read tuning")

## Goal

Eliminate avoidable per-call heap allocations and redundant copies on the two read paths where
RizzDB still trails SQLite in `./scripts/bench/oltp-compare-sqlite.py`:
1. In-transaction projected PK point reads (`Txn::get_by_pk_projected` / `get_by_pk`), where every
   call previously cloned `TableDef`, cloned `Arc<Table>`, and allocated `Vec<usize>`.
2. `PreparedSql` PK point and range-scan fast paths, which previously materialized an intermediate
   `Vec<Vec<Value>>` before transposing into columnar `ResultBatch`.

## Work items

1. **Zero-clone `Txn::get_by_pk_projected`, `get_by_pk_unguarded`, and `scan_range_unguarded` (`crates/rizzdb-txn/src/txn.rs`):**
   - Borrowed `&TableDef` and `&dyn TableReader` directly from the transaction's immutable catalog snapshot (`&*self.catalog`) instead of cloning `TableDef` and `Arc<Table>` per call.
   - Used a stack buffer (`[usize; 8]`) for projected storage slot indices when `columns.len() <= 8` (falling back to `Vec` only for wider projections).
2. **Direct-to-`ResultBatch` construction in `PreparedSql` (`crates/rizzdb-query/src/sql/mod.rs`):**
   - In `try_exec_pk_range` and `try_exec_pk_select`, pushed values directly into typed `Column`s and built `ResultSet::new(meta, vec![ResultBatch::new(cols)])`, eliminating the intermediate `Vec<Vec<Value>>` allocation and `Value::clone` pass.
3. **Zero-copy `ResultSet::rows()` consumption in `oltp_embedded` (`crates/rizzdb-bench/src/oltp_embedded.rs`):**
   - Read column values via borrowed `ResultSet::rows()` instead of `rs.to_rows()` in `2d` and `3b` (matching `sqlite3_column_int64` in the SQLite harness).

## Exit criteria

1. All 3 work items implemented (zero `unsafe`, zero new dependencies) with existing and new tests passing.
2. Measurable improvement on in-transaction point reads and `PreparedSql` range scans in `./scripts/bench/oltp-compare-sqlite.py`, recorded in `## Outcome`.
3. All workspace checks pass (`fmt`, both `clippy` commands, `cargo xtask check-disallowed`, `doc`, `doctest`, `nextest --workspace --profile ci`, `RIZZDB_STORAGE=column`, and `scripts/check-bench-plain.py`).

## Outcome

Measured on the devbox via `./scripts/bench/oltp-compare-sqlite.py` (release measurement build, `testing: off`, 100,000 rows, 1 thread):

| Workload (100,000 rows, 1 thread) | RizzDB Row-LSM | RizzDB Column | SQLite 3.45.1 | Ratio (LSM/SQLite) |
| --- | ---: | ---: | ---: | ---: |
| Bulk load (1k/txn, Sync) | 80,348 rows/s (1245 ms) | 82,993 rows/s (1205 ms) | 108,758 rows/s (919 ms) | **0.74×** |
| On-disk size after load | 14.21 MiB | 11.04 MiB | 3.90 MiB | — |
| Point read (prepared SQL, 1 txn/op) | 392,588 ops/s (p50 1.7 µs) | 343,446 ops/s (p50 1.7 µs) | 202,008 ops/s (p50 3.8 µs) | **1.94×** |
| Point read (1 txn, projected / prep) | 624,796 ops/s (p50 0.8 µs) | 580,707 ops/s (p50 0.8 µs) | 1,120,404 ops/s (p50 0.8 µs) | **0.56×** |
| Range scan 100 rows (RO API) | 13,681 ops/s (p50 66.3 µs) | 11,916 ops/s (p50 68.4 µs) | 44,012 ops/s (p50 20.4 µs) | **0.31×** |
| Range scan 100 rows (prepared SQL) | 11,283 ops/s (p50 80.0 µs) | 9,698 ops/s (p50 88.3 µs) | 44,012 ops/s (p50 20.4 µs) | **0.26×** |
| Mixed OLTP 50/40/10 (Sync / FULL) | 926 ops/s (p50 62.1 µs) | 786 ops/s (p50 943.1 µs) | 845 ops/s (p50 55.6 µs) | **1.10×** |
| Mixed OLTP 50/40/10 (Async / NORMAL) | 88,008 ops/s (p50 11.4 µs) | 93,428 ops/s (p50 9.7 µs) | 33,714 ops/s (p50 8.6 µs) | **2.61×** |

Key gains vs. Phase 41:
- `PreparedSql` point read: **346k → 392.6k ops/s** (p50 **2.0 µs → 1.7 µs**, **1.94× faster than SQLite**).
- In-txn projected point read: p50 **1.0 µs → 0.8 µs** (exact p50 parity with SQLite's 0.8 µs), **561k → 624.8k ops/s**.
- `PreparedSql` 100-row range scan: **9.2k → 11.3k ops/s** (p50 **100.1 µs → 80.0 µs**, **+23 %**).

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

