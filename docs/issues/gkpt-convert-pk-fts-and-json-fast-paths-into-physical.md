---
id: ISS-gkpt
title: "Convert PK, FTS, and JSON fast-paths into physical-plan rules with sanity checker"
status: planned
priority: P1
milestone: MS-0029
depends: [ISS-9b60]
created: 2026-12-13
---

# ISS-gkpt — Convert PK, FTS, and JSON fast-paths into physical-plan rules with sanity checker

## Goal

Today, PK point/range/`IN` fast-paths (`try_exec_pk_select`, `try_exec_pk_in_list`,
`try_exec_pk_range`, `try_exec_fast_path`), FTS pushdown (`try_exec_fts_select`), and JSON
pushdown (`exec_scan_with_json_pushdown`, `exec_agg_with_json_pushdown`) branch directly off
unbound `SelectStmt` ASTs. Across `MS-0028`, these bypasses repeatedly diverged on `ORDER BY`
aliases, `LIMIT`/`OFFSET`, `QueryMemoryPool` metering, cancellation, and column typing.

Express all access-path accelerations as physical-plan optimization rules over the unified bound
plan (`ISS-9b60`):

- Lower PK point/range/`IN`, ordered-index scan, FTS Block-Max WAND, and JSON bitmap pushdown via
  physical-optimizer rules (`refs/datafusion/datafusion/physical-optimizer/src/optimizer.rs`) so
  scoping, output typing, projection/alias order, memory budgets, and cancellation are preserved
  uniformly.
- Add a post-optimization `sanity_checker` (`refs/datafusion/datafusion/physical-optimizer/src/sanity_checker.rs`)
  that verifies output schema, column types, and required sort ordering in debug/test builds (and
  optionally before execution).
- Measure serving PK point/range, FTS BM25 + facets, and JSON pushdown benchmarks before and
  after to ensure zero latency/throughput regression.
