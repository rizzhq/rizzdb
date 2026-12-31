# ADR-0065 — SlotId IR subquery decorrelation, physical-plan optimizer rules, and sanity checker

- **Status:** superseded
- **Created:** 2026-12-14
- **Superseded by:** [ADR-0079](0079-one-logical-plan-algebra-staged-optimizer-and.md), [ADR-0108](0108-bounded-cte-dag-streaming-spilling-window-and.md)
- **Related:** [ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md)

## Context

Correlated subquery execution previously relied on AST-level string rewriting (`__corr_N`
synthetic columns, derived-table alias renaming, and `JOIN ON` predicate lifting) inside a 4.9k-LOC
`subquery.rs` monolith, while PK point/range/`IN`, FTS BM25, and JSON bitmap pushdowns branched
directly off unbound `SelectStmt` ASTs. Those bypasses repeatedly drifted on alias shadowing,
`ORDER BY` resolution, `LIMIT`/`OFFSET`, `QueryMemoryPool` metering, and cancellation.

## Decision

Build subquery unnesting and physical access-path selection on top of the typed `SlotId` IR
([ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md)) and enforce physical-plan invariants with a post-optimization sanity checker:

1. **Algebraic `SlotId` IR decorrelation (`rizzdb-sql/src/decorrelate.rs`,
   `rizzdb-query/src/sql/subquery/decorrelate.rs`):**
   - `try_decorrelate_filter` and `try_decorrelate_scalar_agg` analyze `BoundSelect` / `TypedExpr`
     using integer `ColumnBinding { scope, slot, depth }` coordinates (no `__corr_N` AST string
     rewrites), extracting correlated equijoin keys (`CorrEquiKey`) and uncorrelated inner filters
     (`depth == 0`) into:
     - `DecorrelatedFilter::HashSemiAnti` (`EXISTS` / `NOT EXISTS`)
     - `DecorrelatedFilter::HashInSubquery` (`lhs [NOT] IN (SELECT ...)`, preserving 3-valued
       `NULL` semantics)
     - `DecorrelatedScalarAgg` (single-pass grouped scalar aggregates with exact empty-group
       defaults: `0` for `COUNT`, `NULL` for `SUM`/`AVG`/`MIN`/`MAX`)
   - Non-equi predicates, `OR` across correlation, `LIMIT`/`OFFSET`, `HAVING`, `UNION`, and
     multi-level outer references cleanly fall back to general correlated evaluation.
   - Execution monoliths are split into focused modules: `sql/{mod,ddl,dml,pk_fast}.rs`,
     `sql/expr_eval/{mod,funcs,agg,scan}.rs`, and
     `sql/subquery/{mod,virtual_reader,decorrelate,correlated}.rs`.
2. **Physical-plan optimizer rule pipeline (`rizzdb-query/src/plan/optimizer.rs`):**
   - Introduces `PhysicalOptimizerRule`, `SqlPhysicalPlan` (`PkPoint`, `PkInList`, `PkRange`,
     `FtsPushdown`, `JsonBitmapScan`, `JsonBitmapAgg`, `Generic`), `optimize_sql_physical`, and
     `finalize_sql_physical_plan`.
   - Routes PK point/`IN`/range fast-paths, FTS Block-Max WAND pushdown, and JSON bitmap/subcolumn
     scan and aggregate pushdowns through ordered rules so projection aliases, `LIMIT`/`OFFSET`,
     cancellation, and `QueryMemoryPool` metering follow one contract while keeping zero-reparse
     prepared-statement performance.
3. **Post-optimization sanity checker (`rizzdb-query/src/plan/sanity_checker.rs`):**
   - Exports `verify_plan(&Plan)` and `verify_sql_physical_plan(&SqlPhysicalPlan)`, running
     automatically under `#[cfg(debug_assertions)]` after `plan_from_optimized` and
     `optimize_sql_physical` / `finalize_sql_physical_plan`.
   - Verifies live in-bounds `ColumnId`s across scans/projections/aggregates, output schema arity,
     in-range `ORDER BY` positions, PK key-type admission, and `IndexExtremes` arity.

## Alternatives considered

- **Keep ad-hoc `try_exec_*` bypasses on raw `SelectStmt`:** Leaves every fast path re-implementing
  alias/column resolution, liveness checks, cancellation, and budget guards independently.
- **Full general relational-algebra unnesting (dependent mark/delim joins) in one
  step:** Larger planner rewrite than needed before broader SQL surface (`RIGHT`/`FULL` joins, views,
  window functions); the `SlotId` IR decorrelation boundary handles the common `O(outer + inner)`
  equijoin cases immediately while remaining extensible to general delim joins later.

## Consequences

- Correlated `EXISTS`, `IN`/`NOT IN`, and scalar aggregates execute in `O(outer + inner)` time
  using integer `SlotId` indexing and canonical `SqlSetKey` hashing ([ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md)).
- Debug and test runs automatically catch malformed physical plans or stale `ColumnId` references
  before execution, with zero release-mode latency overhead on hot OLTP point lookups.
- Future access-path accelerations plug into `SqlPhysicalPlan` + `verify_sql_physical_plan` rather
  than adding unverified raw-AST bypasses.
