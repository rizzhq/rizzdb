---
id: ISS-k0cf
title: "FTS and JSON pushdown run as scans under the typed operators instead of their own row loops"
status: planned
priority: P1
milestone: MS-0032
depends: [ISS-gkw3]
split-from: ISS-gkw3
created: 2026-12-14
---

# ISS-k0cf — FTS and JSON pushdown run as scans under the typed operators instead of their own row loops

## Goal

Full-text (`fts_pushdown.rs`, `MATCH ... AGAINST`, `bm25()`) and JSON-path pushdown
(`json_pushdown.rs`, `expr_eval/scan.rs::exec_scan_with_json_pushdown`,
`agg.rs::exec_agg_with_json_pushdown`) each run their own row loop, evaluating `SqlExpr` through
`eval_sql_expr_with` with resolver hooks (`resolve_fts`, `resolve_json`) that intercept
subexpressions. They are a third and fourth copy of filter/project/aggregate.

When this issue closes, an FTS or JSON-bitmap pushdown is a scan that yields batches with its
computed columns (score, extracted path values) as extra slots of the bound plan, and the typed
operators of ISS-gkw3 / ISS-d931 do the filtering, projection, aggregation and ordering above it;
the per-path row loops and the resolver hooks are deleted.
