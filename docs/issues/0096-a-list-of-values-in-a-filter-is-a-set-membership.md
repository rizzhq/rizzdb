---
id: ISS-0096
title: "A list of values in a filter is a set membership test, not a chain of comparisons"
status: done
closed: 2026-12-05
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0091
created: 2026-12-04
---

# ISS-0096 — A list of values in a filter is a set membership test, not a chain of comparisons

## Goal

- `x IN (v1, ..., vn)` (an `OR` of equalities on one column) that no key or index answers
  is evaluated per row as n comparisons: over 1M rows of a column-primary table a list of
  1025 values takes 1.3 s, 5000 values 5.9 s, 20 000 values 24 s and 200 000 values 239 s
  (the session, 2026-12-04, `SELECT COUNT(*) FROM facts WHERE id IN (...)` past the bound of
  ISS-0091's point lookups; the same for a list on a column without an index). The time
  grows with rows times values.
- The class: `IN` lists on any column (ids from another system, a set of statuses or
  categories), and primary-key lists longer than the point lookups take.
- References: DuckDB pushes the list into the scan as one filter
  (`refs/duckdb/src/optimizer/filter_combiner.cpp`, `TryPushdownInFilter`); ClickHouse builds
  a set once and probes it per row (`refs/clickhouse/src/Interpreters/Set.cpp`).
- When closed: a conjunct that is a list of values of one column is evaluated as one
  membership test per row (a sorted array or a hash set built once per statement; a bitmap
  of dictionary codes once ISS-0087 gives codes), pushed into the columnar scan with zone
  maps skipping groups outside the list's minimum and maximum; `NOT IN` likewise; SQL's
  three-valued semantics with NULL in the list kept. Then the bound of the point lookups
  (`MAX_POINT_KEYS`) is set by a measured break-even on both storages. Differential tests
  against the present evaluation.

## Behavior

- **Form.** The simplifier (`simplify_expr`: every query plan, the filters of facets and of
  `UPDATE` / `DELETE`) turns an `OR` whose
  leaves are all `column = literal` on one column into one expression,
  `BoundExpr::InList`: the column, the distinct non-NULL values in ascending order, and
  whether the list held a NULL. It does so when every non-NULL literal is one the column's
  type admits (the rule of the planner's equality conditions); another `OR` stays as it is.
  `x IN (...)` and a chain of `x = a OR x = b` written by hand are the same expression.
- **Value.** For a row: NULL when the column is NULL; TRUE when the value is in the list;
  otherwise NULL when the list held a NULL, else FALSE (SQL's three values; `NOT IN` is the
  negation of that, so a list with a NULL never passes a row under `NOT IN`).
- **Evaluation.** Once per statement the list is sorted; a list of integers (integers,
  decimals, dates, timestamps) also becomes a bitmap over its range when the range is at
  most 64 bits per value, else a hash table. Per batch: an integer column probes it per row;
  a float or text column searches the sorted values; a dictionary column tests each code
  once. Row-at-a-time evaluation (joins' residual predicates, `UPDATE`/`DELETE` filters)
  searches the sorted values.
- **Scan.** A top-level list conjunct gives the columnar scan the range from its least to its
  greatest value (zone maps skip row groups outside it); the list itself stays in the
  residual filter. Key lists (`Scan::RowPoints`), bitmap conditions and facets read the
  list as they read the `OR` of equalities.
- **`explain`** prints `(x IN (a, b, c))`, the first 8 values and then the count.
- **Bound of the point lookups.** Up to `MAX_POINT_KEYS` (4096) keys are read by key
  whatever the table. A longer list (up to 262 144 keys) is read by key while that costs
  less than the scan with the membership test: while keys × 128 ≤ the table's estimated rows
  on a column-primary table, keys × 32 on a row-primary one (the measured cost of a point
  read in scanned rows, rounded towards the scan); without an estimate, the scan.

## Tests

- Kernel (property): `InList` over random columns (integers with a dense and a sparse list,
  floats, text, dictionary, with NULL slots and a NULL in the list) equals the `OR` chain's
  three-valued result per row; under `NOT` too.
- Simplifier: an `OR` of equalities on one column becomes the list (duplicates removed,
  NULL recorded); two columns, a non-equality leaf, or a literal the type does not admit
  leave the `OR`.
- SQL (differential against rows by hand): `IN` and `NOT IN` with 3, 100 and 5000 values on
  a key, an integer, a text and a float column, on a row-primary and a column-primary table,
  with NULLs in the column and in the list, over flushed runs and the memtable.
- Planner: the list's range is in the pushdown of a table-columns scan and the list in the
  residual; `RowPoints` and bitmap plans as before (the existing tests).
- Model: the model evaluates `InList` by its definition, so the differentials cover it.

## Outcome

Delivered as specified, with two differences: the bound of the point lookups became a rule by
the table's size instead of one number (a fixed number is right for one table size only), and
a bitmap of dictionary codes was not needed (a dictionary column tests each entry a batch
uses once).

**Measurements** (the session, 2026-12-05, noisy; 1M rows, `rizzdb-sqlbench`, median of 5
after a warm-up; `SELECT COUNT(*) FROM facts WHERE <column> [NOT] IN (<random values>)`; ms;
DuckDB with one thread and SQLite on the same data, each statement's median of 3;
"before" from the goal above):

| statement | before | column-primary | row-primary | DuckDB | SQLite |
|---|---|---|---|---|---|
| `id IN` 1025 (by key) | 1300 (scan) | 2.2 | 3.1 | 10.5 | 2.1 |
| `id IN` 4096 (by key) | – | 10.2 | 16.0 | 48.7 | 7.3 |
| `id IN` 5000 | 5900 | 13.2 (by key) | 26.8 (by key) | 56.6 | 8.2 |
| `id IN` 20 000 | 24 000 | 39.7 (scan) | 163 (by key) | 195 | 31.3 |
| `id IN` 200 000 | 239 000 | 354 (scan) | 706 (scan) | 2260 | 370 |
| `amount IN` 10 | – | 16.8 | 408 | 6.2 | 0.1 (index) |
| `amount IN` 1000 | – | 24.9 | 381 | 14.0 | 8.9 |
| `amount IN` 20 000 | – | 39.4 | 410 | 161 | 138 |
| `amount NOT IN` 20 000 | – | 38.0 | 397 | 11 539 | 190 |

- A row-primary table's figures for a column without an index are its scan (ISS-0107).
- The break-even of the point reads: a key costs 2.6 µs on the column-primary table (4096
  keys 10.2 ms) against 24 ns a scanned row, and 4 to 9 µs on the row-primary one (4096 keys
  16 ms, 20 000 keys 163 ms) against 370 ns a row; hence the factors 128 and 32.
- A list of 200 000 values spends about 330 ms before the scan (ISS-0108).

**Tests:** `a_list_over_a_column_equals_the_or_of_its_equalities` (kernel, every column
representation), `an_or_of_equalities_on_one_column_is_a_list` (simplifier),
`in_lists_equal_the_rows_kept_by_hand` (SQL, both storages, runs and memtable, `NOT`, NULLs,
`UPDATE` / `DELETE`, the plan), `longer_key_lists_are_read_by_key_only_in_larger_tables`;
the model evaluates the list by its definition. Two expected plan texts changed
(`(a = 1) OR (a = 2)` is printed `a IN (1, 2)`).

**Gates:** pre-push checks (1404 tests). Full checks, 2026-12-05: `cargo nextest run
--workspace` 1617 passed; doc tests; the differentials in release 126 passed; release clippy;
rustdoc with all features (after a fix of one link); `RIZZDB_STORAGE=column` 1617 passed;
`RIZZDB_LSM_TINY=1` 1616 passed and the known failure of ISS-0080. Not run: loom,
`check-bench-plain.py`, the per-crate `cargo check`, rustdoc without features.

**Follow-up:** ISS-0108 (the cost of a very long list before the scan).
