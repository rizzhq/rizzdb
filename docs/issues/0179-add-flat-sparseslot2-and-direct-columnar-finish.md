---
id: ISS-0179
title: "Add flat SparseSlot2 and direct columnar finish for multi-sum SparseGroups"
status: done
priority: P1
depends: []
created: 2026-12-08
closed: 2026-12-08
---

# ISS-0179 — Add flat SparseSlot2 and direct columnar finish for multi-sum SparseGroups

## Goal

In `crates/rizzdb-query/src/aggregate.rs`, `SparseGroups` provides flat single-cache-line open
addressing with 64-ahead prefetch and direct columnar output (`finish_sparse_columns`) only for
`0` (`SparseSlot0`) or `1` (`SparseSlot1`) summed columns. Any single-`I64`-key `GROUP BY` with
two or more `SUM`/`AVG` aggregates — including `SUM(qty), SUM(line_total_cents)` in
`GET /api/analytics` (`WITH top AS (SELECT product_id, SUM(qty), SUM(line_total_cents) FROM order_items GROUP BY product_id ORDER BY revenue_cents DESC LIMIT 10)`)
and `SUM(x), AVG(x)` — falls back to `SparseGroups::Many` (`HashMap<i64, u32>` + 4 separate
vectors, no prefetch), and at `finish()` falls through `merge_kernel()`: sorting all `~117k`
groups by key even under `ORDER BY ... LIMIT 10`, allocating intermediate `self.counts` and
`Vec<Sums>`, and converting them back to `Column`s.

In the 1M-product demo traces, `GET /api/analytics` takes `~70 ms` solo and `184–352 ms` under
concurrency, dominated by the `aggregate` phase on `order_items`.

When this issue closes, 2-sum sparse integer `GROUP BY` runs on a flat 48-byte `SparseSlot2`
open-addressing table with 64-ahead prefetch, and both `SparseGroups::Two` and
`SparseGroups::Many` build output columns directly in `finish_sparse_columns` without key-sorting
or allocating intermediate `counts` / `sums` tables.

## Behavior

1. Add `SparseSlot2 { key: i64, rows: u64, sums: [i128; 2] }` (48 bytes, `rows == 0` empty
   sentinel) and `SparseGroups::Two { slots: Vec<SparseSlot2>, len: usize }` with `grow_two`,
   `merge_two`, and chunk-64 hashed/prefetched `fold` (`slots.len() >= 1 << 12`).
2. Wire `SparseGroups::Two` into `SparseGroups::totals` and `Aggregator::merge_kernel` so
   mixed-NULL batches (where `self.counts` is already non-empty) merge identically to the oracle.
3. Extend `Aggregator::finish_sparse_columns` to handle `SparseGroups::Two` and
   `SparseGroups::Many` (merging any remaining dense-kernel totals directly, dropping
   `slot_of` before allocating output columns, enforcing `NumericOverflow` on `Int64`/`Decimal`
   sums, and charging `GROUP_BYTES` to the query memory budget) and dispatch all non-empty
   `SparseGroups` variants through it in `Aggregator::finish`.

## Tests

- Unit tests in `crates/rizzdb-query/src/exec_kernel_tests.rs` comparing the sparse fast path
  against the per-row oracle for:
  - `SparseGroups::Two` (2 `SUM`s + `COUNT(*)` with `ORDER BY ... LIMIT`, `Decimal` `SUM` + `AVG`,
    `NumericOverflow` on both first and second sum, and mixed NULLs exercising `totals()`).
  - `SparseGroups::Many` (3+ summed aggregates with `ORDER BY ... LIMIT` and `NumericOverflow` on
    direct `finish_sparse_columns`).
- Existing query differential and `sqllogictest` suites across `row` and `column` storage.

## Outcome

Implemented flat `SparseSlot2` open addressing and direct columnar output for multi-sum
`SparseGroups`:

- [`crates/rizzdb-query/src/aggregate.rs`](../../crates/rizzdb-query/src/aggregate.rs):
  - Added 48-byte `SparseSlot2 { key: i64, rows: u64, sums: [i128; 2] }` and `SparseGroups::Two`
    with `grow_two`, `merge_two`, chunk-64 hashed/prefetched `fold` (`slots.len() >= 1 << 12`),
    `totals()`, and `merge_kernel()` support.
  - Extended `Aggregator::finish_sparse_columns` to materialize output columns directly from
    `SparseGroups::Two` and `SparseGroups::Many` (merging remaining dense-kernel totals,
    dropping `slot_of` before output allocation, checking `NumericOverflow` on `Int64`/`Decimal`
    sums, and charging `GROUP_BYTES`), and dispatched all non-empty `SparseGroups` variants
    through `finish_sparse_columns` in `Aggregator::finish` (eliminating key-sorting and
    intermediate `counts`/`Vec<Sums>` allocation ahead of `top_rows_by`).
- [`crates/rizzdb-query/src/exec_kernel_tests.rs`](../../crates/rizzdb-query/src/exec_kernel_tests.rs):
  expanded `compact_sparse_groups_cover_zero_one_many_and_wide_jump` to verify `SparseGroups::Two`
  (full output, Top-K `LIMIT`, mixed-NULL `totals()` fallback, and 2nd-sum `NumericOverflow`) and
  `SparseGroups::Many` (3+ summed aggregates with Top-K `LIMIT` and `NumericOverflow`) against the
  per-row oracle.

Measured on the 1M-product JSON-specs `rizzdb-demo-shop` database (release build):

- `GET /api/analytics` `WITH top AS (SELECT product_id, SUM(qty), SUM(line_total_cents) FROM order_items GROUP BY product_id ORDER BY revenue_cents DESC LIMIT 10)` solo `aggregate` phase:
  `74.89 ms` → `35.74 ms` (`2.1×` faster); total query `~87 ms` → `40.16 ms`.
- `GET /api/analytics` endpoint: p50 `111.85 ms` → `61.09 ms` (warm solo `50.86–54.98 ms`);
  248/248 scenario requests `200 OK` (0 errors).

Verified with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo clippy --workspace --lib --bins -- -D warnings`, `cargo clippy --workspace --all-targets --release -- -D warnings`,
`cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (and
`--all-features`), `cargo test --doc --workspace`, `cargo nextest run --workspace --profile ci`
(`1,517/1,517`), `cargo nextest run --workspace --release --profile differentials` (`133/133`),
`scripts/check-bench-plain.py`, `RIZZDB_STORAGE=column cargo nextest run -p rizzdb-query --profile ci`
(`178/178`), and `scripts/records.py check`. No ADR required (local executor optimization within
existing sparse-grouping design).

