---
id: ISS-0090
title: "The hash aggregate takes any key tuple and every aggregate over every numeric type"
status: done
closed: 2026-12-04
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0090 — The hash aggregate takes any key tuple and every aggregate over every numeric type

## Goal

- The aggregate's typed kernel covers no key or one integer key with COUNT, SUM and AVG of
  integers. Anything else (a second key, a text key, a float argument, MIN or MAX) goes
  through `BTreeMap<Vec<Value>, u32>` (`rizzdb-query/src/exec.rs`) with a key vector
  allocated per row. In the [engine comparison](../experiments/engine-comparison.md) (column-primary, 1M rows): GROUP BY two keys 249 ms
  against DuckDB's 13 and ClickHouse's 64.
- The class: every grouped aggregate outside the one-integer-key case.
- References: DuckDB's `GroupedAggregateHashTable`
  (`refs/duckdb/src/execution/aggregate_hashtable.cpp`) and perfect-hash aggregate;
  ClickHouse's hash table per key shape
  (`refs/clickhouse/src/Interpreters/AggregatedDataVariants.h`).
- When closed: fixed-width key tuples (integers, booleans, floats, dictionary codes once
  ISS-0087 gives them) are packed into one hash key, other keys are serialised; every
  aggregate function over every numeric type runs in the typed kernel; groups are ordered
  only when the statement asks. Differential tests against the present path. With ISS-0084
  (many groups) and ISS-0050 (top-N over groups).

## Behavior

Found at the start (2026-12-04): the per-group accumulation outside the integer kernel is
already typed (`kernels::accumulate`, `Extremes`: sums and extremes by group index, no
`Value` per row). The cost is the assignment of rows to groups: per batch, several key
columns build one `Vec<Value>` per row, and every local group of a batch is then looked up
in an ordered map by comparing key values (a batch of 1000 distinct text keys does 1000
lookups of about ten string comparisons each).

- **Several key columns** are grouped column by column: each column's rows get local group
  numbers with its typed grouping (dictionary codes, integers, text), and the numbers are
  combined pairwise; a key tuple is built once per local group of a batch, not per row.
- **The global index** of groups is a hash map; the output keeps the first-seen order of
  the groups, as before.
- **A dictionary key** (one key column of dictionary codes without strings outside the
  dictionary, as the columnar scan gives since ISS-0087): the aggregator keeps the global
  group of each code of the current dictionary, so consecutive batches of one dictionary
  look a code up in an array; a batch of another dictionary starts a new table.
- **Results do not change**, including the order of groups, the order of sums of floats
  (row order) and the first minimum and last maximum.
- **Not in this issue** (stays planned in ISS-0084, ISS-0050, ISS-0094): the integer
  kernel's shape (one integer key; COUNT, SUM, AVG of integers) is not widened; an
  aggregation with very many groups; top-N over groups without materialising all of them.

## Tests

- `rizzdb-query` kernels: the combined grouping of several columns equals the per-row
  grouping (keys, their order, the group of every row) over random columns of every type
  with NULLs, Dict columns with extras, and row selections.
- The aggregator: batches of one dictionary, of different dictionaries, with extras and
  with NULL keys, folded in any split, equal one batch of plain text (property test).
- The existing differentials (every aggregate against the reference on every path).
- The comparison's grouped statements before and after, in the session.

## Outcome

Delivered as the Behavior section says, which is narrower than the Goal's last item: the
integer kernel is not widened, because the accumulation outside it was already typed and
the cost was the assignment of rows to groups. Two changes in the columnar scan came with
it, found by profiling the grouped statements:

- A chunk that holds dictionary codes and 1 024 rows or more ends at its row group's end
  (the next group's dictionary is another; its values were added string by string, and
  with deep groups of about 5 000 rows nearly every 8 192-row chunk crossed a boundary).
- A group's dictionary is built once the scan has read a quarter as many values as it has
  entries (ISS-0087 built it at as many): with one entry per five rows the first fifth of
  every group went value by value.

Measurements (the session, in memory, the comparison's 1M-row `facts`, column-primary,
medians, ms; before is the state after ISS-0088; digests equal DuckDB's):

| statement | before | after | DuckDB |
|---|---|---|---|
| `GROUP BY` two keys (10 integers × 5 texts), MIN and MAX | 109 | 37 | 15 |
| `GROUP BY` 1000 texts | 178 | 57–70 | 6.7 |
| `GROUP BY` 5 texts | 27.5 | 26 | 6.9 |
| `GROUP BY` 10 integers (the kernel, unchanged) | 8.2 | 9.8 | 5.2 |
| `GROUP BY` 100k integers, top 10 (unchanged path) | 81.5 | 78 | 33 |

Left: the per-group cost of a dictionary's entries in the scan (ISS-0099, a third of
`GROUP BY` 1000 texts); a typed fold for one text key, as integers have (`GROUP BY` 5
texts is the generic fold over a scan of codes; with ISS-0094); many groups and top-N over
groups (ISS-0084, ISS-0050).

Gates: `cargo fmt --all --check`, both clippy runs, release clippy, `cargo xtask
check-disallowed`, `scripts/records.py check`; `cargo nextest run --workspace` 1600 passed;
doc tests; release differentials 126 passed; rustdoc with all features;
`RIZZDB_STORAGE=column` 1600 passed; `RIZZDB_LSM_TINY=1` 1599 passed and the known failure
of ISS-0080. Not run: loom, `check-bench-plain.py`, the per-crate `cargo check`, rustdoc
without features.
