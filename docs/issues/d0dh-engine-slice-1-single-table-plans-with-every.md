---
id: ISS-d0dh
title: "Engine slice 1: single-table plans with every access path, plan cache and streaming"
status: in-progress
priority: P1
milestone: MS-0038
depends: [ISS-zrk8, ISS-0brb]
created: 2026-12-15
adrs: [ADR-0041, ADR-0080]
---

# ISS-d0dh — Engine slice 1: single-table plans with every access path, plan cache and streaming

## Goal

First slice of the new engine: scan, filter, projection, sort, limit and distinct over one table, with primary-key point and range reads, ordered index, bitmap, full-text top-K and JSON path as scan alternatives chosen by the optimizer, a plan cache keyed by statement and catalog version, and results streamed from the root operator. Gate: no old-versus-new difference and the four benchmark suites within 10%.

## Behavior

- **Crate shape.** `rizzdb-exec` gains `ctx` (the query context of ADR-0080), `expr` (one
  evaluator of `TypedExpr` over batches, scalar functions included), `logical` (nodes `Scan`,
  `Filter`, `Project`, `Sort`, `Limit`, `Distinct`, `Values`), `optimizer` (stages of ADR-0079
  that apply to one table: simplify and fold, push predicates and limits, prune columns, choose
  the access path, enforce order and limit, check), `ops` (sources, transforms and sinks of
  ADR-0078 with a single-threaded resumable driver), `storage` (the `Storage` trait, implemented
  for `rizzdb_txn::Txn`; `rizzdb-exec` depends on `rizzdb-txn`) and `cache` (the plan cache).
- **Scalar functions move.** The value-level scalar functions and the regex engine move from
  `rizzdb-query` into `rizzdb-exec`, taking memory and cancellation through a small trait in
  `rizzdb-core` (ADR-0080) instead of the thread-local budget. The old engine calls them through
  an adapter over its budget, so there is one implementation of every function. Functions that
  read the system catalog (`regclass`, `pg_get_*def`) stay uncovered until slice 5.
- **Coverage.** `prepare` covers a `SELECT` over one base table (or none), with `WHERE`,
  expressions in the select list, `ORDER BY` (output positions and expressions), `LIMIT` /
  `OFFSET` (constants or parameters), `DISTINCT`. It answers `None` for joins, grouping,
  aggregates, window functions, subqueries, set operations, CTEs, table functions other than
  the full-text and JSON-path searches, virtual tables and `SELECT ... FOR UPDATE`.
- **Access paths.** One physical scan with alternatives priced by one cost model: table scan
  (with the column scan's pushed value ranges), primary-key point, point set and range,
  ordered-index range and `IN`, bitmap, JSON-path bitmap, full-text top-K, and index extremes
  for `ORDER BY key LIMIT n`. A choice that depends on a parameter value is resolved at
  execution.
- **Streaming.** `Prepared::execute(params, &QueryCtx, &dyn Storage)` returns a stream of
  batches from the root operator; a consumer that stops early stops the scan.
- **Plan cache.** `PlanCache` keyed by statement text, parameter types and catalog version,
  holding `Arc<Prepared>`; bounded by entry count; a DDL commit changes the catalog version, so
  stale entries are never used.
- **Routing for measurement.** `RIZZDB_ENGINE=new` makes the SQL entry points run statements
  the new engine covers on it (the rest on the old one), so the benchmark suites measure it
  before the switch. Without it, the new engine runs only as the differential.

## Tests

- Unit tests per module: evaluator against the old function results, each optimizer stage, each
  access path chosen on a crafted table, the plan cache hit, miss and catalog-version eviction,
  streaming stops the scan early.
- The differential of ISS-0brb over every SQL test, SLT and differential: zero differences on
  the statements this slice covers, with the `COMPARED` count reported by the closeout.
- Benchmarks: the four suites of MS-0032 on the bench host, old engine versus
  `RIZZDB_ENGINE=new`, builds alternated, median per benchmark, none more than 10% slower.
