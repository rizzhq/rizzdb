# Phase 55 — Descending `OrderedIndex` `LIMIT` & Unfiltered `ORDER BY ... LIMIT` Pushdown (ISS-0014)

- **Status:** Done (2026-12-01)
- **Roadmap item:** ISS-0014 (follow-up PK-clustered range-scan cache & large-memtable point-read bound split into ISS-0029)
- **Goal:** Make `ORDER BY col DESC LIMIT k` (both with equality/range prefix like `WHERE category_id = 1 ORDER BY price_cents DESC LIMIT 24` and unfiltered like `ORDER BY price_cents DESC LIMIT 24`) read O(`k`) entries via reverse LSM cursor iteration instead of reading the entire ordered index range or doing a full-table scan.

## Scope

1. **`rizzdb-lsm` (`run/cursor.rs`, `keylog.rs`, `iter.rs`):**
   - Add `RunCursor::seek_last(run, upper)` and `RunCursor::retreat()` to walk run blocks backwards.
   - Add `KeyLogRoot::cursor_rev(lower, upper)` (`KeyLogRevCursor`) to walk sorted `KeyRun`s and tail backwards.
   - Add `RevMergeCursor` over `Mem::Keys` and `Levels`, yielding `prev_key(ts)` in strictly descending key order with exact MVCC visibility (largest `entry.ts <= ts` across all sources).
2. **`rizzdb-txn` (`table.rs`, `lsm/read.rs`, `reference.rs`, `testing.rs`, `ordered.rs`):**
   - Add `TableReader::index_entries_rev(ts, index, range, before, max)` using `RevMergeCursor` on LSM and `.rev()` on Reference.
   - Implement `Txn::index_read_rev` and rewrite `IndexKeep::Last` in `Txn::index_range_keep` to read backwards with doubling tie-extension (mirroring `IndexKeep::First`) instead of loading the entire range.
3. **`rizzdb-query` (`plan.rs`):**
   - Allow `ordered_scan` to select an ordered index even when `m == 0 && !ranged` if `keep != IndexKeep::All` (unfiltered `ORDER BY col [ASC|DESC] LIMIT k`), using `KeyRange::all()`.
   - Prefer indexes with `keep != IndexKeep::All` when scoring equal-prefix candidates.
4. **Tests & Demo Shop:**
   - Added `descending_ordered_index_limit_and_unfiltered_pushdown` in `crates/rizzdb-query/tests/sql.rs` verifying `EXPLAIN` (`keep=last(5)` / `keep=last(4)`), ties at the `LIMIT` boundary, uncommitted write-set overlay (inserts + deletes), and O(`LIMIT`) `ordered_entries_asked` (< 64 on 2,000 rows).
   - Added `idx_products_cat_price (category_id, price_cents)` in `crates/rizzdb-demo-shop/src/seed.rs`.

## Outcome

- Implemented reverse LSM key-tree iteration (`RunCursor::seek_last`/`retreat`, `KeyLogRevCursor`, `RevMergeCursor`), `TableReader::index_entries_rev`, `Txn::index_read_rev`, O(`LIMIT`) `IndexKeep::Last`, and unfiltered `ORDER BY ... LIMIT` ordered-index pushdown in `rizzdb-query`.
- Verified with `descending_ordered_index_limit_and_unfiltered_pushdown` plus full `rizzdb-lsm`, `rizzdb-txn`, `rizzdb-query` (including `ordered_planner` and `sqllogictest` SQLite differential), and `rizzdb-demo-shop` suites.
- Split remaining PK-clustered range-scan cache & large-memtable point-read bound into ISS-0029.

