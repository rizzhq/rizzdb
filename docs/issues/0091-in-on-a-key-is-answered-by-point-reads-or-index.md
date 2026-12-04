---
id: ISS-0091
title: "IN on a key is answered by point reads or index seeks"
status: done
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
closed: 2026-12-04
---

# ISS-0091 — IN on a key is answered by point reads or index seeks

## Goal

- `x IN (a, b, c)` is parsed into `x = a OR x = b OR x = c`, and the planner has a point
  read only for one `pk = literal`: ten rows by a list of primary keys take 20.8 ms on a
  column-primary table and 2254 ms on a row-primary one (a full scan), against 0.06 ms
  (SQLite), 0.98 (DuckDB) and 5.0 (ClickHouse) in the [engine comparison](../experiments/engine-comparison.md).
- The class: "the rows with these ids" (a page of results, an ORM's eager load) and
  `status IN (...)` filters, in every application.
- References: SQLite seeks the index per list value (`refs/sqlite/src/wherecode.c`,
  `codeINTerm`); ClickHouse's key condition on a set
  (`refs/clickhouse/src/Storages/MergeTree/KeyCondition.cpp`); DuckDB pushes the list into
  the scan (`refs/duckdb/src/optimizer/filter_combiner.cpp`, `TryPushdownInFilter`).
- When closed: `IN` over literals and parameters stays one node; on the primary key it is
  one batched point read (`get_many_by_pk_projected`), on the leading column of an ordered
  index a seek per value, elsewhere a set predicate pushed into the scan; `NOT IN` and nulls
  keep SQL's semantics. Tests: differentials against SQLite with duplicates, nulls, empty
  and long lists; the plan shows the access path.

## Behavior

- **What is recognised.** A top-level conjunct of the filter that is an `OR` tree of
  equalities between one column and non-NULL literals the column's type admits. `x IN (a, b)`
  is parsed into exactly that, so `IN` lists and hand-written `x = a OR x = b` plan alike, in
  SELECT, UPDATE and DELETE. A list with a NULL, `NOT IN`, and an `IN` under an `OR` with
  another column are not recognised and plan as before.
- **On a one-column primary key:** the scan is `RowPoints`, the distinct keys read as one
  batch of projected point reads (`Reader::get_many_by_pk_projected`, which now also returns
  the row ids): only the columns the statement needs, the storage's grouped and hinted reads.
  The answered conjunct leaves the residual filter; the other conjuncts stay. One equality
  on the key keeps its `RowPoint`; with both, the single point wins and the list is a
  residual.
- **Bound:** at most 4096 distinct keys (`MAX_POINT_KEYS`); a longer list plans as before
  (a scan with the filter). The bound is about where a scan of a table's columns in memory
  costs as much as a point read per key, not a figure of one deployment (1024 in the first
  draft of this spec; 4000 keys measured at 9 ms against a 20 ms columnar scan).
- **Order and duplicates:** rows come out in `RowId` order like every scan, each row once
  whatever the list repeats; `ORDER BY` and `LIMIT` apply above as for any scan.
- **Explain:** `RowPointLookup <table> keys=[k1, k2, ...]` (the first eight keys, then the
  count).
- **Forced paths:** `AccessPath::Row` takes it too; a forced index or table-columns path is
  unchanged.
- **Not in this issue** (filed as follow-ups): a list on the leading column of an ordered
  index as a seek per value, and a list on an unindexed column as a set predicate pushed
  into the columnar scan (with ISS-0088). A list on a bitmap-indexed column is already a
  bitmap scan.

## Tests

- `rizzdb-query` planner tests: the plan and its explain text for a list on the key, with
  other conjuncts (residual kept), with duplicates, with one key, with a NULL, `NOT IN`, a
  list past the bound, a composite key (not taken), a forced path.
- A property test: random tables and random lists (present and absent keys, duplicates),
  the rows equal those of the same statement forced to a full scan; row-primary and
  column-primary (`RIZZDB_STORAGE=column` runs the suite on the second).
- SQL: `IN` with literals and with parameters, inside a transaction that has written rows
  of the list (inserted, updated, deleted), UPDATE and DELETE by a list.
- `rizzdb-txn`: `get_many_by_pk_projected` returns the row ids, absent keys as `None`.
- The comparison's query before and after, both storages, in the session.

## Outcome

Delivered as specified for the primary key, with the bound at 4096 keys and two additions:

- **A stack overflow found by the tests, fixed here.** The parser read `IN` lists and
  chains of `AND`, `OR`, `+ -` and `* /` in loops that the nesting cap (64) does not count,
  and built a tree as deep as the chain is long: an `IN` list of 50 000 values or a sum of
  100 000 terms aborted the process (before this issue as well; in a debug build from about
  1000). Now `IN`, `AND` and `OR` chains are balanced trees (the parser, and
  `combine_conjuncts` where the planner rebuilds a filter), so 200 000 values run; arithmetic
  is not associative and its chains are capped at 256 operators with a parse error. A filter
  built deep through the `Expr` API by a caller is the caller's.
- `Reader::get_many_by_pk_projected` (and `Txn`'s) returns the row ids
  (`rizzdb_txn::ProjectedRow`), which the executor's batches need.

**Measured** (the session, 1M rows, files in memory, one thread; ms):

| statement | before, row-primary | before, column-primary | after, row-primary | after, column-primary | SQLite | DuckDB |
| --- | --- | --- | --- | --- | --- | --- |
| ten rows by `IN` list, another list each repeat (the comparison's query) | 2254 | 20.8 | 0.28 | 0.33 | 0.035 | 0.90 |
| the same list repeated | | | 0.045 | 0.040 | | |
| `SELECT *`, ten keys, repeated | | | 0.072 | 0.071 | | |
| 1000 keys, `COUNT(*)` | | | | 7.4 | | |
| 4000 keys, `COUNT(*)` | | | | 9.2 | | |

The statement went from a table scan to point lookups: 8000 times faster on the default
storage, 60 times on column-primary, now 3 times ahead of DuckDB and 8-9 times behind
SQLite; what is left is the cost of a point read of a row the caches have not seen
(ISS-0098), the same 0.03 ms a single row by key costs.

Not done, as the spec said: a list longer than the bound or on a column without an index is
still one comparison per value per row (1025 keys: 1.3 s; 20 000: 24 s; ISS-0096, which also
sets the bound by measurement), and a list on the leading column of an ordered index
(ISS-0097).

**Tests:** `a_list_of_primary_keys_is_read_by_point_lookups` and the property test
`key_lists::a_key_list_equals_the_reference` (`rizzdb-query/tests/query.rs`: plans, explain
text, the cases not taken, own writes, both storages against the reference evaluator);
`in_list_on_the_primary_key_reads_by_key` and `very_long_chains_run_or_are_refused`
(`tests/sql.rs`); parameters in `prepared_statements_oltp_crud_range_and_errors`
(`rizzdb/tests`); `rows_by_many_keys_are_the_rows_key_by_key` (`rizzdb-txn`).

**Gates:** the pre-push checks (fmt, both clippy runs, `check-disallowed`, `records.py check`,
the fast tier: 1381 passed); the full checks: the workspace suite (1594 passed), doc tests,
the release differentials (121 passed), release clippy, rustdoc with all features; the suite
under `RIZZDB_STORAGE=column`: 1593 passed and `concurrent_transactions_match_the_model`
failed once (not reproduced in 3 runs alone and 4 runs of the crate's suite; its
scheduling-dependent assertion, noted in ISS-0072); under `RIZZDB_LSM_TINY=1`: 1593 passed
and the known ISS-0080 failure. Not run: loom, `check-bench-plain.py`, the per-crate
`cargo check`, rustdoc without features.

**Follow-ups:** ISS-0096 (set membership for long lists and unindexed columns), ISS-0097
(ordered index), ISS-0098 (the cost of an uncached point read).
