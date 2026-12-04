---
id: ISS-0089
title: "LIKE is compiled once into a prefix, suffix or substring search over bytes"
status: planned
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
