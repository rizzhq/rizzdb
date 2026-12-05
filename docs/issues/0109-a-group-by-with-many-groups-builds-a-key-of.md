---
id: ISS-0109
title: "A GROUP BY with many groups builds a key of values for every group of every batch"
status: done
closed: 2026-12-05
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0084
created: 2026-12-05
---

# ISS-0109 — A GROUP BY with many groups builds a key of values for every group of every batch

## Goal

- A grouped aggregate outside the integer kernel (several key columns, a text or float key,
  a key with NULLs) groups each batch typed, then builds one `Vec<Value>` per group of the
  batch and looks it up in the map of all groups (an allocation, a hash of the values and a
  comparison of values each). With many groups nearly every row of a batch is a group of
  its own, so this is paid per row.
- The case that shows it (the session, 2026-12-05, 1M-row `facts` joined to 100k
  `big_dims`, column-primary): `SELECT b.segment, f.big_id, COUNT(*), SUM(f.qty) ... GROUP BY
  b.segment, f.big_id ORDER BY q DESC, f.big_id LIMIT 10` takes about 560 ms (measured
  beside other work) against DuckDB's 38 ms with one thread; of 80 stack samples 59 are in
  the aggregate's fold, 36 in the lookup of the key and 17 in building the keys.
- The class: `GROUP BY` of two or more columns, or of one text or float column, with many
  groups (by customer and day, by product and region).
- When closed: a group of a batch is found among all groups by a hash and a comparison of
  its row's stored values; a key of values is built once per new group.

## Behavior

- No change in results: groups stay in first-seen order, NULL is a group of its own, a key's
  values are equal by the rule of `Value` (a float by its canonical bits).
- The map of all groups is keyed by the hash of the key's stored values (the integer of an
  integer, decimal, date or timestamp, the bytes of a text whether the column holds texts
  or dictionary codes, a float's bits); groups of one hash are told apart by comparing the
  row's slots with the group's key.
- The memory charged per group and the count of groups are as before; the keys of a batch's
  groups are no longer built (nor charged).
- The groups' keys are kept as one typed column per `GROUP BY` column (they are the output's
  key columns as they stand), not as a list of values per group.
- The output's order is unchanged (key order, then `ORDER BY`, ties in key order). With
  `ORDER BY` and a `LIMIT` below the number of groups, the first groups are selected with
  the key as the tie-break, without a sort of every group by its key; otherwise the groups
  are sorted by the typed key columns.

## Tests

- Kernel (property): for random key columns of every representation (integers, floats,
  booleans, texts, dictionary codes with strings outside the dictionary, NULLs) the hash of
  a row's slots equals the hash of the row's values, and the slots equal exactly the keys
  that the values equal.
- The aggregator over several batches with repeated and new keys in several representations
  of one column (a text column in one batch, dictionary codes in the next) equals the
  per-row oracle (`exec_kernel_tests`, the existing differentials of grouped aggregates).
- SQL: a two-key `GROUP BY` over a join with many groups equals the groups by hand.

## Outcome

Delivered as specified. The profile after the first step (the lookup by stored values)
showed two more costs of the same class, which are part of this change: the keys kept as a
list of values per group (an allocation per group and three or four cache misses per
lookup), and a sort of every group by its key before the top groups were selected.

**Measurements** (the session, 2026-12-05, noisy; the comparison's 1M-row `facts`, 100k-row
`big_dims`; `rizzdb-sqlbench`, 7 runs after a warm-up, before and after interleaved twice,
the lower median of the two; ms; DuckDB with one thread and SQLite on the same data):

| statement | column-primary | row-primary | DuckDB | SQLite |
|---|---|---|---|---|
| join, `GROUP BY` text and integer, 100k groups, top 10 | 549 → 317 | 1356 → 1028 | 40 | 1541 |
| `GROUP BY` two integers, 1M groups, top 10 | 1085 → 417 | 1593 → 941 | 66 | 671 |
| `GROUP BY` text and integer, 10k groups, top 10 | 229 → 125 | 956 → 949 | 21 | 660 |
| `GROUP BY` two keys, 50 groups, `MIN` and `MAX` | 43.5 → 32.5 | 763 → 750 | 15 | 2276 |
| `GROUP BY` 1000 texts | 37 → 34 | 768 → 737 | 4.5 | 446 |
| `GROUP BY` 100k integers, top 10 (the kernel; only the selection changed) | 94 → 56 | 520 → 520 | 25 | 575 |

- Left on the column-primary table: one probe of the table of groups per row, each a cache
  miss or two (about 200 ns a row with 100k groups), and the growth of a dozen vectors per
  new group; DuckDB probes a batch at a time against keys stored in rows. That is ISS-0084's
  subject (a note is added there).
- A row-primary table's grouped statements over a text key take twice its scan (ISS-0110).

**Tests:** the grouping property test now checks that a row's slots hash and compare as its
values do, for every representation; `group_by_several_columns_with_many_groups_equals_the_groups_by_hand`
(SQL, both storages, a join, NULL keys, more rows than a batch); the existing differentials
of grouped aggregates and of the limited order (`a_limited_order_selects_the_same_groups_as_the_sort`).

**Gates:** pre-push checks (1405 tests). Full checks, 2026-12-05: `cargo nextest run
--workspace` 1618 passed; doc tests; the differentials in release 126 passed; release clippy;
rustdoc with all features; `RIZZDB_STORAGE=column` 1618 passed; `RIZZDB_LSM_TINY=1` 1617
passed and the known failure of ISS-0080. Not run: loom, `check-bench-plain.py`, the
per-crate `cargo check`, rustdoc without features.

**Follow-ups:** ISS-0084 (the probe per row), ISS-0110.
