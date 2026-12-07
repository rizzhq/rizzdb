---
id: ISS-0074
title: "MIN and MAX of an indexed column from the index's ends"
status: done
priority: P2
milestone: MS-0014
depends: []
created: 2026-12-04
closed: 2026-12-07
---

# ISS-0074 — MIN and MAX of an indexed column from the index's ends

## Goal

`MIN(col)` or `MAX(col)` with no filter reads every row even when `col` is the primary key
or has an ordered index (the demo's start reads `MAX(id)` of two tables, about 0.75 G
instructions cold, ISS-0046). An ordered index or the primary key holds the answer at its
first or last live entry.

When the issue closes, such an aggregate is answered from the index's end (skipping entries
not visible at the snapshot), for every table with such an index, and the plan shows it.

From the suggestion box (2026-12-03).

## Outcome

- Added `TableReader::key_entries` and `TableReader::key_entries_rev` across all table storages (`LsmAuthority` via `MergeCursor` / `RevMergeCursor` over `Tree::Keys`, `RefAuthority`, `AppendOnlyColumnar`, and `FaultyTable`), plus `Txn::pk_extreme` and `Txn::index_extreme` which read the first or last live entry in a range with write-set overlay and decode the key/index tuple directly without fetching any rows from the row store.
- Exposed `supports_index_extremes`, `pk_extreme`, and `index_extreme` on `Reader` (`Txn<'_>` and `VirtualReader`), added `ExtremeSource` and `Scan::IndexExtremes` in `crates/rizzdb-query/src/plan.rs` (handling ungrouped `MIN`/`MAX` over single-column or composite primary keys and readable `ASC`/`DESC`/nullable ordered indexes, with optional equality prefixes and exact range bounds and zero residual filter), formatted `IndexExtremes` in `EXPLAIN`, and executed it directly in `crates/rizzdb-query/src/exec.rs::run_counted` (preserving `NotCovered` automatic fallback when any source uses an ordered index).
- Verified across row-primary, column-primary, reference, and append-only columnar storages, MVCC snapshots, tombstones, uncommitted own writes, NULL skipping on both `ASC` and `DESC` indexes, composite keys, reopen after checkpoint, builder `Trace::rows_fetched == 0`, and SQLite 3 differential tests (`min_and_max_from_pk_and_ordered_index_ends`, `sql_differential_against_sqlite`).
- Measured over pgwire TCP (`psycopg`, release `rizzdb-server`, 200k rows):
  - `SELECT MAX(id) FROM facts`: **0.154 ms** (row) / **0.162 ms** (column) vs **36.0 ms** (row) / **10.7 ms** (column) full scan.
  - `SELECT MIN(id), MAX(id) FROM facts`: **0.184 ms** (row) / **0.211 ms** (column).
  - `SELECT MIN(ts), MAX(ts) FROM facts` (`idx_facts_ts`): **0.277 ms** (row) / **0.388 ms** (column) — well under the MS-0014 E4 `< 0.5 ms` target.
  - Generalization `SELECT MIN(amount), MAX(amount) FROM facts WHERE region_id = 3` (composite `(region_id, amount DESC)` with 5% NULLs): **0.240 ms** (row) / **0.302 ms** (column).

