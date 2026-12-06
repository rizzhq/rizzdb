---
id: ISS-0122
title: "UPDATE and DELETE by a predicate read the whole table into memory"
status: done
closed: 2026-12-06
priority: P0
milestone: MS-0008
depends: []
split-from: ISS-0095
created: 2026-12-05
---

# ISS-0122 — UPDATE and DELETE by a predicate read the whole table into memory

## Goal

- ISS-0095's measurement: an UPDATE or DELETE whose filter is not `pk = literal` calls
  `Txn::scan`, which returns every row of the table as a `Row`, then evaluates the filter
  row by row. On 1M rows of 16 columns an UPDATE of 121 rows takes 1.9 s and 685 MiB of
  memory; 1 % of the rows 2.1 to 2.9 s (DuckDB 14 ms, SQLite 0.2 s). The memory grows with
  the table, not with the rows changed: a resource bound is missing (hence P0).
- The class: every UPDATE and DELETE by a predicate other than the primary key's equality,
  on a table of any storage: by a range, by an indexed column, by `IN`, by several
  predicates.
- When closed: the statement finds its rows as a SELECT with the same filter would (the
  planner's access path: an index, key ranges, the columnar scan with pushed predicates),
  in batches, so its memory is bounded by the rows it changes (its write set) and a batch,
  not by the table; figures before and after for 1 row, 1 % and all rows, row-primary and
  column-primary, with an index and without.

## Behavior

- An `UPDATE` or `DELETE` whose filter is not the primary key's equality (and one without
  a filter, and `TRUNCATE`) finds its rows by running `SELECT <primary key> FROM t WHERE
  <filter>` in its transaction: the planner's access path (an index, a key range, the
  columnar scan with pushed predicates), in batches, with the transaction's own writes.
  It then reads each row by its key and writes it. It holds the keys of the rows it
  changes and its write set, not the table.
- The filter is a `SELECT`'s `WHERE`: what that accepts (and rejects) the statement does.
  The rows changed and the count returned are those the filter is true for, as before.
- A read by key in a transaction with writes (`Txn::get_by_pk`, and so every row of the
  statements above) finds the transaction's own row holding the key through the write
  set's key count (one lookup) instead of comparing the key with every row written: a
  statement changing n rows was quadratic in n.

## Tests

- `rizzdb-query` `sql::update_and_delete_by_a_predicate_change_the_rows_a_select_returns`:
  a row-primary and a column-primary table with rows in a run, in the memtable and in the
  transaction's own writes; updates and deletes by a range of an unindexed column, by an
  indexed column, by a list of keys, over a nullable column, twice over the same rows in
  one transaction, with no row, with an unknown column, without a filter; the rows equal
  a model's after every statement.
- `rizzdb-txn` `keys::own_write_uniqueness_matches_a_model`: after every random insert,
  update, patch and delete, the read by key returns the model's row (reference, LSM and
  column storages).

## Outcome

- Delivered as specified. Measured with the comparison's write class (1M rows, the
  development session, one run, the median of three statements; before → after):

  | statement | row-primary | column-primary | DuckDB | SQLite |
  | --- | --- | --- | --- | --- |
  | UPDATE of 1 % of the rows by a predicate | 2105 → 348 ms | 2723 → 126 ms | 13 | 214 |
  | DELETE of 1 % of the rows by a predicate | 2291 → 488 ms | 2949 → 286 ms | 77 | 412 |
  | peak memory of the class | 703 → 200 MiB | 752 → 188 MiB | 467 | 46 |

- Of the gain, the bounded read is about half (row-primary 2105 → 1123 ms, the memory at
  once); the rest is the read by key, which compared the key with every row the
  transaction had written (60 % of the samples at 10 000 rows).
- What is left (a sampled profile, row-primary): the scan finding the keys about half
  (ISS-0107), the second read of each row by its key a quarter (the blocks of a table
  larger than the cache are read again), the commit a seventh. ISS-0125: the scan gives
  the rows with their ids, one read.
- Gates: the pre-push checks (1423 tests) and the full checks' nextest, doc tests, the
  differentials in release, clippy in release, rustdoc with all features, the
  column-primary and tiny-LSM runs (the latter with the known failure of ISS-0080). Not
  run: loom, `check-bench-plain.py`, each crate's own `cargo check`, rustdoc without
  features, shellcheck.
