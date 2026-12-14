---
id: ISS-dkz2
title: "Fix 5 boundary P0 defects from MS-0029 verification audit"
status: done
priority: P0
milestone: MS-0029
depends: []
created: 2026-12-14
closed: 2026-12-14
---

# ISS-dkz2 — Fix 5 boundary P0 defects from MS-0029 verification audit

## Goal

Fix the 5 boundary P0 defects found by the blind 4-domain verification audit on `0290fb1` (where Domains 2 and 4 plus all refactored LSM/sidecar/FTS/facet cores had 0 P0s):

1. **D1 P0-1 (`rizzdb-txn/src/ordered.rs`)**: Add ID-only `index_read_row_ids` for `index_range_keep_columns` when `columns.is_empty()` and `keep == IndexKeep::All`, preventing wide encoded `Key` retention from bypassing `QueryMemoryPool` in facet range queries.
2. **D1 P0-2 (`rizzdb-txn/src/{ordered,lsm/read,table,txn/read}.rs`)**: Poll `rizzdb_core::check_query_cancel()?` in ordered-index count/read/walk loops and primary-key range walks, and count walked tombstone chunks against `max_entries` in `key_entries_within_range`.
3. **D3 P0-1 (`rizzdb-sql/src/parser.rs`)**: Track and propagate `select_max_height` across `parse_select` and all subquery expression boundaries (`ScalarSubquery`, `Exists`, `ArraySubquery`, `InSubquery`, quantified `= ANY`/`<> ALL`) so cumulative AST height stays strictly `<= MAX_TREE_DEPTH`.
4. **D3 P0-2 (`rizzdb-sql/src/{parser,describe,ir}.rs`, `rizzdb-query/src/sql/subquery/virtual_reader.rs`)**: Cap total per-statement CTEs at `MAX_CTES = 64`, share CTE column schemas via `Arc<[(String, DataType)]>` in `describe.rs` and `ir.rs` with per-CTE `check_query_cancel()?`, and meter virtual table column metadata in `VirtualReader::register`.
5. **D3 P0-3 (`rizzdb-sql/src/coercion.rs`)**: Coerce each `JOIN ON` predicate against the incremental `FROM` + preceding-`JOIN`s scope in `coerce_select_branches_in_meta` so later `JOIN` columns cannot introduce spurious ambiguity that skips float coercion in earlier `LEFT`/`LEFT SEMI`/`LEFT ANTI JOIN ON` clauses.

## Outcome

Fixed all 5 boundary P0 defects from the blind 4-domain verification audit on `0290fb1`:
- Added ID-only `Txn::index_read_row_ids` in `crates/rizzdb-txn/src/ordered.rs` and routed `index_range_keep_columns` through it when `columns.is_empty()` and `keep == IndexKeep::All`, eliminating wide-`Key` retention that bypassed `QueryMemoryPool`.
- Added cooperative `rizzdb_core::check_query_cancel()?` polling in `LsmAuthority::index_entries_count` (`crates/rizzdb-txn/src/lsm/read.rs`), `TableReader::index_entries_count` (`crates/rizzdb-txn/src/table.rs`), `Txn::index_read` / `index_read_rev` / `index_entries_within_range` / `index_read_row_ids` (`crates/rizzdb-txn/src/ordered.rs`), and `Txn::key_entries_within_range` (`crates/rizzdb-txn/src/txn/read.rs`), and counted walked tombstone chunks against `max_entries` in `key_entries_within_range`.
- Tracked `select_max_height` in `Parser` (`crates/rizzdb-sql/src/parser.rs`) across `parse_select` and every subquery expression boundary (`ScalarSubquery`, `Exists`, `ArraySubquery`, `InSubquery`, quantified `= ANY`/`<> ALL`) so cumulative AST height stays strictly `<= MAX_TREE_DEPTH`.
- Added `MAX_CTES = 64` in `crates/rizzdb-sql/src/parser.rs`, shared CTE schemas via `Arc<[(String, DataType)]>` in `crates/rizzdb-sql/src/describe.rs` and `crates/rizzdb-sql/src/ir.rs` with per-CTE `check_query_cancel()?`, and metered virtual-table column metadata in `crates/rizzdb-query/src/sql/subquery/virtual_reader.rs`.
- Built incremental per-join `BindScope`s in `coerce_select_branches_in_meta` (`crates/rizzdb-sql/src/coercion.rs`) so earlier `JOIN ON` clauses never see later `JOIN` columns.
- Added regression coverage (`verification_round4_p0_regressions` in `crates/rizzdb-query/tests/fast/sql/fts.rs`).
- Verified with `scripts/check-closeout.py --pre-push`: all 8 steps passed (`1570/1570` nextest `ci` tests).

