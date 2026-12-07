---
id: ISS-0165
title: "Speed up ordered-index scans, add single-cursor COUNT(*) fast path, and calibrate unbounded ordered-index cost"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0165 — Speed up ordered-index scans, add single-cursor COUNT(*) fast path, and calibrate unbounded ordered-index cost

## Goal

An unbounded `OrderedIndex` range count (`SELECT COUNT(*) AS cnt FROM products WHERE stock <= 10` matching 175,773 of 1,000,000 rows on column-primary `products`) currently takes `183.8 ms` (`182.28 ms` in `ordered_read`, `1.58 MB` memory) because:
1. `Txn::index_read` pulls in `work_batch = 1024` chunks (`176,128` entries asked = 172 separate `MergeCursor::new` seeks), `LsmAuthority::index_entries` allocates 3 heap buffers per entry (`next_key`, `Key::from_bytes`, `key.clone()`), `Txn::index_read` sorts all 175,773 keys even when the transaction write set is empty, and `index_range_keep_columns` materializes and sorts a 175,773-element `Vec<RowId>` just to count rows.
2. `unbounded_ordered_or_cheaper` models unbounded `OrderedIndex` scans with `choose_bitmap_vs_scan` (designed for Roaring Bitmaps with near-zero candidate iteration cost), ignoring the LSM ordered-index walk overhead and miscounting `fetch_cols` on `COUNT(*)`, so it picks `OrderedIndex` over a 1-column `TableColumnsScan` even at 17.5% selectivity on column-primary tables.

When this issue closes:
- `LsmAuthority::index_entries` and `key_entries` reuse a single key buffer via `MergeCursor::next_key_into` and check upper range bounds before allocating, eliminating redundant per-entry `Box<[u8]>` / `Key` allocations.
- `Txn::index_read`, `Txn::index_read_rev`, and `Txn::key_read_unguarded` skip sorting when the transaction has no live writes to the table (committed entries are already strictly sorted).
- A single-cursor zero-allocation `TableReader::index_entries_count` / `Txn::index_range_count` fast path answers ungrouped `COUNT(*)` over answered `OrderedIndex` and `OrderedIndexIn` ranges directly in `exec.rs` (0 `Vec<RowId>` materialization, 1 `MergeCursor` seek, accurate write-set overlay).
- Unbounded `OrderedIndex` cost selection in `cost.rs` / `unbounded_ordered_or_cheaper` is empirically calibrated against release measurements of `OrderedIndex` vs `TableColumnsScan` (distinguishing count-only scans from row-fetching scans on both column-primary and row-primary tables).
- Tests verify `index_range_count` exactness with uncommitted writes (insert/update/delete), empty/contradictory ranges, `OrderedIndexIn`, `LIMIT 0`, zero `RowsFetched` on count-only ordered scans, and calibrated planner choices.

## Outcome

- Updated `LsmAuthority::index_entries` and `key_entries` (`crates/rizzdb-txn/src/lsm/read.rs`) to use `MergeCursor::with_bounds` and `next_key_into` with zero-allocation byte-slice upper-bound checks (`in_upper_bound`) and single end-of-chunk `chunk.last` allocation.
- Updated `Txn::index_read`, `Txn::index_read_rev` (`crates/rizzdb-txn/src/ordered.rs`), and `Txn::key_read_unguarded` (`crates/rizzdb-txn/src/txn/read.rs`) to skip sorting committed entries when the transaction has no live writes in range.
- Added single-cursor zero-allocation `TableReader::index_entries_count` (`crates/rizzdb-txn/src/table.rs`, overridden in `LsmAuthority` and forwarded in `FaultyTable`), `Txn::index_range_count` (`crates/rizzdb-txn/src/ordered.rs`), `Reader::index_range_count` (`crates/rizzdb-query/src/reader.rs`, `VirtualReader` in `subquery.rs`), and an ungrouped `COUNT(*)` fast path in `crates/rizzdb-query/src/exec.rs` for answered `OrderedIndex` and `OrderedIndexIn` scans.
- Calibrated unbounded ordered-index selection via `OrderedCostInput` / `estimate_ordered_vs_scan` / `choose_ordered_vs_scan` (`crates/rizzdb-query/src/cost.rs`, wired into `unbounded_ordered_or_cheaper` in `crates/rizzdb-query/src/plan.rs`) against a 200k-row release sweep:
  - Column-primary `COUNT(*)` via `index_range_count`: `0.23 ms` (1%), `1.12 ms` (5%) vs `TableColumnsScan` `1.20 ms` (crossover ~5.5%; at 17%, `TableColumnsScan` wins `1.25 ms` vs `3.75 ms`, and ~10× faster than before even when `OrderedIndex` runs).
  - Column-primary 1-col `SUM(price)`: crossover ~2.5% (`0.70 ms` vs `1.26 ms` at 1%, `3.22 ms` vs `1.37 ms` at 5%).
  - Row-primary `COUNT(*)`: crossover ~61% (`3.72 ms` vs `13.86 ms` at 17%, `13.22 ms` vs `14.27 ms` at 60%).
  - Row-primary 1-col `SUM(price)`: crossover ~11% (`8.02 ms` vs `14.09 ms` at 5%, `19.79 ms` vs `15.18 ms` at 17%).
- Lowered `HISTORY_REFS` in `tools/xtask/src/refs.rs` from 3363 to 3361.
- Added `ordered_index_crossover_matches_measured_sweep` in `crates/rizzdb-query/src/cost.rs` and `ordered_index_single_cursor_count_and_cost_crossover` in `crates/rizzdb-query/tests/sql.rs`.
- Verified with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `scripts/records.py check`, `cargo nextest run -p rizzdb-query --release --profile differentials` (13/13 passed), and `cargo nextest run --workspace --profile ci` (1492/1492 passed).

