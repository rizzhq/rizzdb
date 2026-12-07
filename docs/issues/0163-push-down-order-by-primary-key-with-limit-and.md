---
id: ISS-0163
title: "Push down ORDER BY primary key with LIMIT and OFFSET onto key-tree scans"
status: done
priority: P1
depends: []
created: 2026-12-07
closed: 2026-12-07
---

# ISS-0163 — Push down ORDER BY primary key with LIMIT and OFFSET onto key-tree scans

## Goal

Queries ordering by the primary key with `LIMIT` — both unfiltered (`SELECT ... FROM products ORDER BY id ASC LIMIT 25 OFFSET 0`) and PK-ranged keyset pagination (`WHERE id > last_id ORDER BY id ASC LIMIT 25`, or with a residual filter such as `WHERE category_id = 3 AND id > last_id ORDER BY id ASC LIMIT 25`) — currently do not push `ORDER BY ... LIMIT` down onto the primary key tree (`Tree::Keys`). On 1M rows in `products`, `ORDER BY id ASC LIMIT 25 OFFSET 0` falls back to `TableColumnsScan products`, examining all 1,000,000 rows, decoding 11,000,000 values, and sorting 1,000,000 rows (`509.2 ms`).

When this issue closes:
- `Scan::RowRange` carries `keep: IndexKeep` (mirroring `Scan::OrderedIndex`), and the planner pushes `ORDER BY <pk prefix> [ASC|DESC] LIMIT n` into `Scan::RowRange` (both unfiltered via `KeyRange::all()` and PK-ranged via `pk_range`, including composite primary keys with exact prefix / tie handling and `Float64` guard) on both column-primary and row-primary tables.
- `Txn::scan_range_keep_columns` reads only the kept `IndexKeep` key entries from `Tree::Keys` (`key_entries` / `key_entries_rev`) with write-set overlay and fetches only those kept `RowId`s' projected columns from storage (for `ORDER BY id ASC LIMIT 25`, 25 rows instead of 1,000,000).
- When `Scan::RowRange` is selected with `keep = IndexKeep::All` (residual filter present), `ORDER BY <pk prefix> [ASC|DESC]`, and `LIMIT n`, execution uses chunked early-stopping `Txn::scan_range_filter_limit` (with optional bitmap prefilter and projected predicate evaluation, mirroring `Txn::index_range_filter_limit`).
- SQL execution skips the unnecessary `apply_distinct_and_offset` row copy when `!distinct && offset == Some(0)`.
- `EXPLAIN` renders `keep=first(n)` / `keep=last(n)` on `RowRangeScan` when active, and tests cover ASC/DESC, unfiltered + keyset PK ranges, composite PKs (prefix ties and equality-prefix + next column), uncommitted write-set overlay (insert/update/patch/delete), residual-filter early-stop, and bounded row fetches.

## Outcome

- Added `Txn::scan_range_keep_columns` and `Txn::scan_range_filter_limit` (backed by `key_read_unguarded` / `key_keep_read_unguarded` over `TableReader::key_entries` / `key_entries_rev` with write-set overlay, unique full-PK fast path, composite-PK tie preservation, optional bitmap prefilter, and projected predicate evaluation) in `crates/rizzdb-txn/src/txn/read.rs`, wired through `Reader` (`crates/rizzdb-query/src/reader.rs`) and `VirtualReader` (`crates/rizzdb-query/src/sql/subquery.rs`).
- Extended `Scan::RowRange` with `keep: IndexKeep` in `crates/rizzdb-query/src/plan.rs`, added `match_pk_order` / `pk_keep_of` to push down `ORDER BY <pk prefix> [ASC|DESC] LIMIT n` for unfiltered (`KeyRange::all()`) and PK-ranged queries (including composite PKs and `Float64` guard) on both column-primary and row-primary tables, enabled leading-PK residual elimination for composite PKs, rendered `keep=first(n)` / `keep=last(n)` in `EXPLAIN`, and wired execution in `crates/rizzdb-query/src/exec.rs`.
- Skipped unnecessary `apply_distinct_and_offset` row materialization in `crates/rizzdb-query/src/sql/mod.rs` when `!distinct && offset == Some(0)`.
- Lowered `HISTORY_REFS` in `tools/xtask/src/refs.rs` from 3365 to 3363.
- Added `pk_order_by_limit_pushdown_and_early_stop` in `crates/rizzdb-query/tests/sql.rs` verifying both column-primary and row-primary tables, unfiltered/keyset ASC & DESC, bounded `RowsFetched` (10/7/5/4 rows out of 2,000), composite PK ties & suffix ordering, residual early-stop, and uncommitted write-set overlay.
- Verified with `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo clippy --workspace --lib --bins -- -D warnings`, `cargo xtask check-disallowed`, `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`, `scripts/records.py check`, `cargo nextest run -p rizzdb-query --release --profile differentials` (13/13 passed), and `cargo nextest run --workspace --profile ci` (1489/1489 passed).

