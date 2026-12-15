---
id: ISS-d0dh
title: "Engine slice 1: single-table plans with every access path, plan cache and streaming"
status: done
priority: P1
milestone: MS-0038
depends: [ISS-zrk8, ISS-0brb]
created: 2026-12-15
adrs: [ADR-0041, ADR-0080]
closed: 2026-12-15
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

## Outcome

- **Coverage and shape (deviation).** `rizzdb-exec` runs a covered single-table `SELECT` as one
  `SelectPlan` (`select.rs`): a source (table read, no table, later the aggregate row), the
  filter, outputs, sort, distinct, offset and limit, with point reads of the whole key answered
  straight from the stored row. The spec's `logical` / `optimizer` / `ops` modules became
  `select.rs` (plan and pipeline), `access.rs` (facts of the filter, the access paths and their
  price), `fts.rs` (full-text matches and top-K pages), `storage.rs` (the `Storage` trait for
  `Txn`) and `cache.rs` (the plan cache); the staged optimizer of ADR-0079 lands as the slices
  bring joins.
- **Access paths.** Table scan with pushed value ranges; primary-key point, point set and range
  (key order kept, keys only when no column is read); ordered-index ranges and `IN` sets with
  keep rules for `ORDER BY … LIMIT`; bitmap intersections; JSON-path bitmap candidates; full-text
  matches and ranked top-K pages; index extremes. A choice that depends on a parameter is
  resolved at execution. Not ported: the old JSON ordered top-N and `LIKE` prefix pushdown (the
  filter answers them on a scan).
- **Plan cache and routing.** `cache::PlanCache` keyed by text, parameter types and catalog
  version; a prepared statement memoizes its plan. `RIZZDB_ENGINE=new` routes covered `SELECT`s
  through it; the statement time is read only when a statement reads it.
- **Differential: MET.** Zero differences; the closeout compared 2,429 statements in the pre-push
  suite and 8,760 in the release differentials.
- **Benchmarks: NOT MET for one metric.** Bench host, `engine-ab-4` (commit `0697494`, five
  interleaved rounds; its A/A half had no metric over 10%): every routed metric within 10% or
  faster (`sql_pk_point` −56%, `sql_pk_in_50` −41%, `sql_fts_topk_bm25` −27%, `sql_pk_range_100`
  −18%, `oltp/3b` −15%, `sql_pk_range_5000_rows` +0.3% after the row-cache fix below), except
  `oltp/2d. Point read (prepared SQL)` at +15% (+12% to +16% over four runs), which a devbox does
  not reproduce. Unrouted DML metrics moved by up to +68% (`fts_update_docs`) against ±14% in the
  A/A half. Both are ISS-f7e6, which the switch (ISS-zsh6) now depends on.
- **Fixes found by the gate.** One-key point reads go from the stored row to the output columns;
  key-ordered range reads skip a row cache too small to serve half a chunk (it cost the range
  read 240 instructions a key once point reads had filled it); the statement clock is read
  lazily; `engine-ab` runs an A/A comparison before the A/B one.
