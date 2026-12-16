---
id: ADR-0087
title: "SQL is the one query entry: the builder query executor and the old engine removed"
status: accepted
created: 2026-12-16
issues: [ISS-zsh6]
---

# ADR-0087 — SQL is the one query entry: the builder query executor and the old engine removed

## Context

With every `SELECT`, `EXPLAIN`, `INSERT`, `UPDATE` and `DELETE` routed to `rizzdb-exec`
(ADR-0079), `rizzdb-query` still held a second engine: the builder query executor
(`rizzdb_query::{execute, execute_traced, run, plan, explain}` over `Query`, with its access
paths `Scan`, forced paths `AccessPath` and `Trace`), the logical rewrites and physical planner
it ran on, and the old SQL routes (join tree, subquery executor, FTS and JSON pushdowns,
vectorized expressions, DML executor). Only tests, benchmarks and the old engine's own cost
calibration (`rizzdb-experiment scan-costs`) called the builder executor; no public facade
(`rizzdb`, `rizzdb-server`) exposed it.

## Decision

- SQL is the one query entry. `rizzdb-query` keeps the SQL entry points (`execute_sql*`,
  `prepare_sql`, `PreparedSql`), which parse, bind and run on `rizzdb-exec`, the facet API
  (`facets`, `facet_rows*`, `explain_facets`), `QueryMemoryPool` and query control, and the
  row-constraint checks of bulk loads and `COPY` (`CompiledTableConstraints`,
  `InsertFkValidator`, `check_row_foreign_keys`).
- The builder executor and every module only it or the old SQL routes used are deleted: the
  `plan`, `exec`, `operators`, `logical_exec`, `rewrite` and `coop` modules, and the old
  `sql` routes. `Query`, `Expr` and the builder functions stay in `rizzdb-core` as the facet
  API's filter language; the facet planner keeps the few planner helpers it shares
  (`facets::support`).
- Benchmarks and tests that ran builder queries run the same queries as SQL. Where they compared
  forced access paths, they compare the statement with a form no index answers (a column plus
  0, or concatenated with `''`); where they read `Trace`, they read `SqlQueryStats` (the plan
  line and rows fetched). Tests of the old planner's path choices and plan text are deleted
  with it; the new engine's choices are tested in `rizzdb-exec` and through `EXPLAIN`.

## Alternatives considered

- **Keep `execute(&Query)` by rendering a builder query as SQL:** a second spelling of a
  subset of SQL, with forced paths the new engine does not have; every caller was a test or a
  benchmark that reads as well in SQL.
- **Keep the old executor for the builder API:** two engines to maintain and to keep equal,
  which ADR-0079 set out to end.

## Consequences

- The production code of the SQL and execution crates shrinks below the milestone's bound.
- A path can no longer be forced; benchmarks that compared forced paths now compare a query
  with an unindexable form of it, and `facet-sel`'s `bitmap` and `auto` lookups run the same
  statement.
- The `scan-costs` experiment and its `q3-profile` step are gone: the constants they measured
  were the old executor's.
