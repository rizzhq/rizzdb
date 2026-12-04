---
id: ISS-0089
title: "LIKE is compiled once into a prefix, suffix or substring search over bytes"
status: in-progress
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
