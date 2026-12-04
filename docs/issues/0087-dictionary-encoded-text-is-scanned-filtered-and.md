---
id: ISS-0087
title: "Dictionary-encoded text is scanned, filtered and grouped by code"
status: done
closed: 2026-12-04
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0087 — Dictionary-encoded text is scanned, filtered and grouped by code

## Goal

- The storage encodes low-cardinality text as a dictionary (`rizzdb-lsm/src/encoding.rs`),
  but a scan materialises one `Arc<str>` per row, a filter compares strings per row and
  GROUP BY hashes and orders strings. In the [engine comparison](../experiments/engine-comparison.md) (column-primary, 1M rows): text equality
  155 ms against DuckDB's 7.9; GROUP BY a text of 5 values 152 ms against 7.1; of 1000 values
  290 ms against 8.2. The same GROUP BY on an integer of 10 values takes 10.5 ms.
- The class: filters and groupings on status, category, country and other text of few
  distinct values, in every schema.
- References: DuckDB's dictionary vectors (`refs/duckdb/src/storage/compression/dict_fsst.cpp`,
  `planner/table_filter_state.cpp` `TryFilterDictionary`,
  `execution/aggregate_hashtable.cpp` `TryAddDictionaryGroups`); ClickHouse's
  `LowCardinality` (`refs/clickhouse/src/Columns/ColumnLowCardinality.*`,
  `Interpreters/AggregationMethod.h`).
- When closed: a scan of a DICT chunk returns codes with the chunk's dictionary
  (`ColumnVec::Dict`); a pushed text predicate is evaluated once per dictionary entry and
  applied to the codes, a chunk without a matching entry is skipped; the aggregate maps a
  chunk's dictionary entries to groups once and adds by code; text is materialised for
  returned rows only. Differential tests against the present path on PLAIN and DICT chunks,
  nulls, and dictionaries that differ between chunks.

## Behavior

Found at the start (2026-12-04): the executor already works on codes. `ColumnVec::Dict`
columns are filtered once per dictionary entry (`kernels::cmp_typed`), ordered by code and
grouped by code per batch (`kernels::group`); what is missing is that the LSM columnar scan
never produces one: `ValueChunk::decode_range` builds a string per slot of a DICT Text
chunk. So this issue is the scan's side.

- **Scan output.** A scan slot of type Text whose chunk is DICT-encoded is emitted as a
  `ColumnVec::Dict` over the chunk's entries (sorted and distinct by the format's rule G8):
  the dictionary is built once per loaded group and slot (each entry checked as the
  per-value path checks it, G9 and G12), the slots' codes are copied without building
  values, and the fused check folds the codes as before. PLAIN and RLE Text chunks, Json and
  Bytes are emitted as before.
- **A batch spanning groups** keeps the first group's dictionary; the values of a later
  group with another dictionary (or PLAIN chunks, memtable rows, merge winners) are added by
  value (`Dict`'s extras): correct, without the code path's speed. Row groups hold tens of
  thousands of rows against batches of about a thousand, so this is the rare case.
- **The pushed filter on a Dict column** is evaluated once per dictionary entry and applied
  to the codes.
- **Logical results do not change:** a `Dict` column equals the `Text` column of the same
  strings; every consumer of scan batches accepts either.
- **Not in this issue:** skipping a chunk whose dictionary has no entry in the filter's range
  (zone maps already skip by minimum and maximum), a dictionary shared across the batches'
  global GROUP BY state (the per-batch grouping by code leaves one map lookup per distinct
  code per batch), codes for RLE chunks.

## Tests

- `rizzdb-lsm`: a scan over DICT Text chunks returns `Dict` columns whose values equal the
  per-value decode's, with NULLs, with a filter on the text column and on another column,
  dense and sparse selections, a batch spanning two groups with different dictionaries, DICT
  next to PLAIN groups, merge winners and memtable rows over a Dict column; a corrupted
  dictionary entry or code is reported as before (the G-rule tests run on both paths).
- `rizzdb-core`: `Column::set_from` into a `Dict` target.
- The existing differentials and the suite under `RIZZDB_STORAGE=column` (every query test on
  column-primary tables) are the gate for the consumers.
- The comparison's text queries before and after, in the session; a table of another shape
  (many distinct values per chunk) to check the dictionary's build cost does not regress it.

## Outcome

Delivered as specified, with one addition found by the measurement of another shape:

- **The dictionary is built only when it pays.** The first version built a chunk's dictionary
  at the first read of the slot; a read of about ten rows spread over the table from a slot
  of 1000 distinct values went from 7 to 21 ms. A group's dictionary is now built once the
  scan has read as many of the slot's values in the group as the dictionary has entries;
  until then values are built one by one, as before.
- A group whose rows lie under newer versions (every row the winner of a merge) is read by
  value as before: the code path is the bulk and filtered slices of clean groups.
- `Column::set_from` writes into a `Dict` target (it refused one before).

Measurements (the session, in memory, the comparison's 1M-row `facts`, column-primary,
medians of 15, ms; before is the build of the parent commit; every statement returns the
same rows before and after):

| statement | before | after | DuckDB |
|---|---|---|---|
| `COUNT, SUM WHERE status = 'shipped'` (5 values) | 162 | 27 | 6.4 |
| `GROUP BY status` | 148 | 27 | 6.4 |
| `GROUP BY tag` (1000 values) | 284 | 183 | 6.6 |
| `tag, id ORDER BY tag DESC, id LIMIT 5` | 103 | 57 | |
| `MIN(tag)` of 10 % of the rows by another column | 39 | 37 | |
| `tag` of ~10 rows spread over the table | 7.1 | 6.4 | |
| `tag` of 21 rows by a key range | 0.051 | 0.057 | |

What is left of the text gap is not the scan's: the aggregate looks each batch's groups up
by string in an ordered map (`GROUP BY tag`), and a text key has no typed kernel
(`GROUP BY status` against 9.6 ms for ten integer groups): ISS-0090. The filtered count is
now at the cost of an integer filter passing as many rows (ISS-0088, ISS-0094).

Gates: `cargo fmt --all --check`, both clippy runs, `cargo xtask check-disallowed`,
`scripts/records.py check`; `cargo nextest run --workspace` 1597 passed; doc tests; release
differentials 124 passed; release clippy; rustdoc with all features;
`RIZZDB_STORAGE=column` 1597 passed; `RIZZDB_LSM_TINY=1` 1596 passed and the known failure
of ISS-0080. Not run: loom (no code under loom changed), `check-bench-plain.py`, the
per-crate `cargo check`, rustdoc without features.
