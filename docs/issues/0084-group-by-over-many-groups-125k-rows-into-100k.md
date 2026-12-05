---
id: ISS-0084
title: "GROUP BY over many groups: 125k rows into 100k groups take 85-105 ms on one vCPU"
status: done
closed: 2026-12-05
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0068
created: 2026-12-04
---

# ISS-0084 — GROUP BY over many groups: 125k rows into 100k groups take 85-105 ms on one vCPU

## Goal

- The demo's top-products query groups 125k order lines by product (about 100k groups), sums
  two columns, sorts and keeps 10. Its aggregate phase takes 85-105 ms on one Cloud Run vCPU
  (job run `an-5ee1137-1`; 104 ms in the session) and charges 18.8 MB, about 0.8 us and
  150 bytes a row. The scan of the same rows takes 15 ms.
- It is most of the analytics page's warm time (157 ms on the deployed demo) and a third of
  its first request (293 ms against E2's 300 ms: the margin is thin).
- When closed: the cost is profiled first on a reference (DuckDB, the same data and query, in
  the session) and on data other than the demo's (few groups, all-distinct groups, text
  keys); then the hash aggregate's per-row cost with many groups is cut, or the issue records
  why it cannot be.

## Notes

- 2026-12-05, after ISS-0109 (a group is found by its row's stored values, keys are typed
  columns, the top groups are selected without a sort of all): the comparison's 1M rows
  into 100k groups by a text and an integer key over a join take 317 ms against DuckDB's 40
  with one thread; 1M groups by two integers 417 ms against 66. Of the join statement's
  stack samples about half are the probe of the table of groups, one per row (the table's
  entry, the group's key slots and, for a text key, the row's own string are each a cache
  miss). References probe a batch at a time against keys stored in rows beside their hash.

## Behavior

The class of workloads: a `GROUP BY` whose groups are a large share of its rows (thousands
to millions of groups), by one or several keys of any type, over a table or a join, with or
without `ORDER BY … LIMIT`. Results do not change; no setting.

- **The table of groups.** An aggregation's groups are found in an open-addressing table of
  8-byte slots (the upper half of the key's hash and the group's number), at most half full.
  A probe compares the stored half hash before it reads a key; the table grows from the
  groups' stored hashes without reading a key.
- **The key hash.** The hash of a group key (not the hash maps of joins and `DISTINCT`,
  whose tables take other bits) ends with a fold of a full product's two halves, so
  keys that differ only in the high bits of a word (texts by their last bytes, integers by
  high bits) differ in the bits a table takes its bucket and its tag from. Before, 10 000
  keys of 1000 such texts and a small integer had 1024 distinct tags, and half of the
  lookups compared a wrong group's text.
- **One lookup a row for batches of many groups.** A batch is first grouped on its own (its
  distinct keys, then one lookup a distinct key). When more than a quarter of a batch's rows
  (of 64 or more) are groups of their own, the following batches skip that step: the rows'
  hashes are computed a key column at a time and each row is looked up once, 64 rows at a
  time with the rows' first slots read ahead. The aggregation returns to per-batch grouping
  when all its groups are at most a quarter of a batch's rows.
- **Text keys held as dictionary codes.** In that path a key column of dictionary codes
  hashes each code's text once per dictionary (not once a row), kept while the batches bring
  the same dictionary, and the groups' keys share one string per distinct text, so a row's
  text equals a group's by pointer in the common case. A dictionary far larger than the
  batch, or a column with texts outside its dictionary, takes the row-by-row hash.
- **Aggregate state.** A group holds a sum slot only for aggregates that sum a column and an
  extreme slot only for `MIN`/`MAX`.
- **The first groups of many.** With `ORDER BY … LIMIT` whose first sort key is an integer
  column without NULLs, 1024 or more groups and a limit of at most an eighth of them, the
  candidates are cut by that key alone (selection of the limit-th value) before the full
  order is taken among them.
- **Order and limit over a join's aggregate.** `ORDER BY` and `ORDER BY … LIMIT` above an
  aggregate over a join are evaluated by the aggregate (the first groups by selection), as
  they already are over one table, in place of a sort of every group in a node above it;
  a result set sorted in a node above appends batches without copying each value.

## Tests

- `kernels::tests::the_table_of_groups_equals_a_map`: random inserts and lookups against a
  map, with hashes that collide in the lower bits, the upper bits and all bits, across
  growth; a missing key.
- `kernels::tests::key_hashes_spread_over_buckets_and_tags`: texts that differ in their
  last bytes beside an integer, small integers, integers that differ in high bits, pairs:
  nearly all tags distinct, buckets filled as an even spread fills them.
- `kernels::tests::typed_grouping_equals_generic_grouping` (extended): the rows' hashes a
  column at a time equal the hashes row by row and the values' hashes, with a dictionary
  column's hashes from its codes or without, NULLs included.
- `exec::kernel_tests::many_groups_a_batch_equal_the_groups_counted_by_hand`: two and three
  keys of integers, texts and dictionary codes with NULLs; batches of many groups, few
  groups and fewer than 64 rows in one aggregation (the path taken, left and taken again);
  the same dictionary again, another dictionary, texts outside the dictionary; filtered
  rows; `COUNT`, `SUM`, `MIN`, `MAX` against a map by hand. Mutation-checked: a stale
  dictionary's table fails it.
- `exec::kernel_tests::the_first_of_many_groups_are_the_sorts_first`: 6000 groups, sums that
  tie across the cut, NULL sums, both directions, limits around the ties.
- `sql::group_by_several_columns_with_many_groups_equals_the_groups_by_hand` (extended): the
  groups of a join and of one table in an order by the sum and the keys, both directions,
  without a limit and with limits of 1 to more than the groups, on both storages.
- The differential suites (`queries_match_the_reference_on_every_path`, sqllogictest) cover
  the unchanged results.

## Outcome

Delivered as specified; the profile of the reference came first (Notes) and named the
probe of the table of groups as half of the time. What was built, in the order of its
effect:

- `kernels::GroupTable` replaces the map of group keys, with the direct path
  (`Aggregator::groups_by_hash`, `kernels::rows_hash`), aggregate slots only where read, the
  cut of candidates in `top_rows_by`, and `ORDER BY`/`LIMIT` over a join's aggregate taken
  by the aggregate (`join::eval_aggregate`).
- Per dictionary, each code's hash and one shared string a distinct text
  (`Aggregator::code_texts`, `strings`).
- The fold at the end of a group key's hash (`FxHasher::folded`). The profile after the two
  steps above still showed string compares: of 1.5M key compares of the text-and-integer
  statement 0.5M were against a wrong group, because the keys' 32-bit tags had 1024
  distinct values for 10 000 groups. The fold is not applied to the hash maps of joins and
  `DISTINCT` (it cost a join by integer keys 10 %; ISS-0115).

Measured in the session (1M-row comparison table, column-primary, 2 MiB row groups, one
thread, warm, the minimum of two interleaved runs, milliseconds; DuckDB with `threads=1`):

| statement | before | table and direct path | + codes' hashes | + fold | DuckDB |
|---|---|---|---|---|---|
| join, text and integer keys, 100k groups, first 10 by a sum | 302 | 94 | 91 | 91 | 41 |
| two integer keys, 1M groups | 370 | 175 | 178 | 193 | 64 |
| text and integer keys, 10 000 groups | 79 | 71 | 52 | 36 | 19 |
| one integer key, 100k groups, first 10 | 56 | 47 | 45 | 48 | 25 |
| two keys, 50 groups, `MIN` and `MAX` | 28.7 | 27.7 | 27.8 | 27.7 | |
| 1000 texts (grouped by dictionary code) | 9.5 | 8.9 | 8.7 | 9.0 | 4.5 |
| join to 100k rows, 5 groups (before and after in one run) | 38.9 | | | 38.9 | |

The fold costs the statement with 1M groups by two integers about 7 % (their unfolded
hashes spread more evenly than random ones); it is kept because a table whose tags
collide for a common shape of text keys is the worse failure. On the row-primary table the
same statements went from 630 to 382, 640 to 463 and 541 to 442 ms; the rest is the row
scan (ISS-0107).

The demo's top-products statement (the Goal's 85-105 ms on one Cloud Run vCPU) is the
shape of the first row; it was not measured again on Cloud Run.

Follow-ups: ISS-0114 (the remaining factor of 2 to 3 against DuckDB with many groups),
ISS-0115 (the hash maps of joins and `DISTINCT` with such text keys).

**Gates:** pre-push checks (fmt, both clippy runs, `check-disallowed`, `records.py check`,
nextest `ci`: 1415 passed). Full checks on the tree holding ISS-0112 and
ISS-0084 together: nextest 1628 passed; doc tests; the differentials in release (127
passed); clippy in release; rustdoc with all features; `RIZZDB_STORAGE=column` 1628 passed;
`RIZZDB_LSM_TINY=1` 1627 passed and 1 failed
(`compact_table_rewrites_flushed_runs_into_larger_row_groups`, the known ISS-0080). Not run:
loom, `check-bench-plain.py`, the per-crate `cargo check`, rustdoc without features,
shellcheck.

