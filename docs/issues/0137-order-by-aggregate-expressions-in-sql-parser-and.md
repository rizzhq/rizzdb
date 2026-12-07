---
id: ISS-0137
title: "ORDER BY aggregate expressions in SQL parser and binder"
status: planned
priority: P2
milestone: MS-0014
depends: []
created: 2026-12-07
---

# ISS-0137 — ORDER BY aggregate expressions in SQL parser and binder

## Goal

- Standard OLAP queries such as `SELECT grp, SUM(amount) FROM facts GROUP BY grp ORDER BY
  SUM(amount) DESC LIMIT 20` fail with `invalid query: unexpected trailing token Some(LParen)`
  because `crates/rizzdb-query/src/sql/parser.rs` (`ORDER BY`) parses only a column reference or
  alias (`parse_col_ref`), not aggregate or general expressions (caught in Probe C of
  [perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)).
- When closed: `ORDER BY` accepts aggregate expressions (both matching a projected aggregate and
  unprojected aggregates) and ordinal positions, verified against SQLite/DuckDB differentials.
