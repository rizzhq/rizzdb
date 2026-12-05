---
id: ISS-0089
title: "LIKE is compiled once into a prefix, suffix or substring search over bytes"
status: done
closed: 2026-12-04
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0089 — LIKE is compiled once into a prefix, suffix or substring search over bytes

## Goal

- `sql_like_match` (`rizzdb-query/src/ast.rs`) collects the text and the pattern into
  `Vec<char>` for every row and runs a general matcher: `LIKE '%text%'` over 1M long texts
  takes 338 ms against 45 (DuckDB), 90 (SQLite) and 2.7 (ClickHouse) in the [engine comparison](../experiments/engine-comparison.md).
- The class: any search by substring, prefix or suffix of a text column.
- References: DuckDB rewrites the common shapes to `contains`, `prefix`, `suffix`
  (`refs/duckdb/src/optimizer/rule/like_optimizations.cpp`); ClickHouse searches the column's
  byte buffer at once (`refs/clickhouse/src/Functions/MatchImpl.h`, `Common/Volnitsky.h`).
- When closed: a pattern is compiled once per statement into an exact, prefix, suffix or
  substring match over bytes, or a general matcher without per-row allocation; tests against
  the present matcher on random texts and patterns, multi-byte characters, `_` and escapes.

## Behavior

- A `LIKE` pattern is compiled into a `LikePattern`: without `_`, its literal pieces between
  `%` (an exact comparison, a prefix, a suffix, pieces found in order by substring search
  over the bytes); with `_`, a list of tokens matched over the text's characters without a
  buffer per row. `%` and `_` are always wildcards (there is no escape, as before).
- The executor's batch filter compiles a literal pattern once per batch and tests a text
  column's strings in place; a column of dictionary codes is tested once per dictionary
  entry. A pattern that is a column, or a subject that is not a column, is evaluated row by
  row as before, through the same matcher.
- Results do not change. Not in this issue: a `LIKE` tested inside the columnar scan on the
  stored bytes (the scan still builds each string), an index for substring search.

## Tests

- The compiled matcher equals the present one (kept as the test's reference) on random
  texts and patterns over a small alphabet with multi-byte characters, `%` and `_`, and on
  the edge cases (empty text and pattern, only wildcards, a piece longer than the text,
  overlapping prefix and suffix).
- The batch filter over Text and Dict columns (extras, NULLs) with `LIKE` and `NOT LIKE`
  equals the row-by-row evaluation.
- The comparison's `LIKE` statement before and after, in the session.

## Outcome

Delivered as specified, with two differences found by measuring:

- A piece is searched by a plain byte loop, not `str::find`: the standard search prepares
  a searcher per call, which cost more than the search in texts of tens of bytes (a
  first version with it: 214 ms where the loop gives 126).
- A dictionary column is tested once per entry the batch uses, not once per entry: the
  executor's batches hold 1 024 rows (the engine's work bound) and a group's dictionary
  may hold as many entries.

Measurements (the session, in memory, the comparison's 1M-row `facts`, column-primary,
medians of 9, ms; `COUNT(*)` with the predicate; before is commit 3f4d1b4):

| predicate | before | after | DuckDB |
|---|---|---|---|
| `label LIKE '%kiba%'` (the comparison's statement; long texts, no row passes) | 327 | 126 | 35 |
| `label LIKE 'ab%'` | 274 | 103 | |
| `label LIKE '%k_ba%'` (1 % pass) | 332 | 174 | |
| `tag LIKE '%a%'` (1000 distinct texts, dictionary codes, every row passes) | 226 | 104 | |
| no predicate, `COUNT(label)` (the scan of the column alone) | 103 | 107 | |

Left: the scan builds each row's string before the test, which is now most of the
statement (ISS-0100); a pattern with `_` is matched token by token over characters
(70 ns a row here), without the pieces' search.

Gates: `cargo fmt --all --check`, both clippy runs, release clippy, `cargo xtask
check-disallowed`, `scripts/records.py check`; `cargo nextest run --workspace` 1602 passed;
doc tests; release differentials 126 passed; rustdoc with all features;
`RIZZDB_STORAGE=column` 1602 passed; `RIZZDB_LSM_TINY=1` 1601 passed and the known failure
of ISS-0080. Not run: loom, `check-bench-plain.py`, the per-crate `cargo check`, rustdoc
without features.
