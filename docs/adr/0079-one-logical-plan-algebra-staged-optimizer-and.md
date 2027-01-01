# ADR-0079 — One logical plan algebra, staged optimizer and physical plan in rizzdb-exec

- **Status:** accepted
- **Created:** 2026-12-15
- **Related:** [ADR-0041](0041-foundation-crate-and-index-crate.md), [ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md), [ADR-0078](0078-physical-execution-is-push-pipelines-of-sources.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0090](0090-consolidate-primary-key-onto-ordered-unique.md), [ADR-0105](0105-security-invariants-trust-boundaries-pre-auth.md)

## Context

Unifying SQL execution onto one logical plan and one physical executor requires fixing their shape.
Between the bound statement and rows the engine has about 25 routes (22 for `SELECT`), a
single-table `LogicalPlan`, a physical `Plan` with ten scan variants, two expression languages
(`TypedExpr`, `BoundExpr`) with about six evaluators, functions matched by name in about 72
arms, a `Reader` trait of about 55 methods, and no engine-wide plan cache. Parameters are
substituted into the AST and the statement is bound again on every execution.

## Decision

**Crate.** A new crate `rizzdb-exec` holds `logical`, `optimizer`, `physical`, `expr` and `ops`.
It depends on `rizzdb-core` and `rizzdb-sql` and replaces `rizzdb-query`. Its entry is
`prepare(bound, catalog) -> Prepared` and `execute(&Prepared, params, ctx, storage, sink)`.

**Input.** The bound statement of `rizzdb-sql`: slots, final types, parameters as `Param`
nodes. No AST type crosses the crate boundary and nothing is bound twice.

**Expressions.** One typed `Expr` (slot, constant, `Param`, call by `FuncId`, cast, `CASE`,
boolean connectives, subquery reference). Function signatures and their `FuncId` live in a
registry in `rizzdb-sql`; `rizzdb-exec` holds one vectorized implementation per `FuncId`. One
evaluator runs over `Batch`; a row is a batch of one. Constant folding calls that evaluator.

**Logical nodes.** Every node has an output schema of slots and types.

- Sources: `Scan(table)`, `VirtualScan` (`pg_catalog`, `information_schema`), `Values`,
  `TableFunction` (full-text and JSON path search), `CteRef`.
- Relational: `Filter`, `Project`, `Join` (inner, left, semi, anti, each with an optional
  null-aware flag for `NOT IN`), `Aggregate`, `Sort`, `Limit`, `Distinct`, `SetOp`.
- Subqueries: `Apply(outer, inner, kind)` with outer references as correlated slots. The
  optimizer rewrites it to a join where it can; the rest runs as a physical apply operator.
- DML: `Insert`, `Update`, `Delete` over a child plan; `RETURNING` is a `Project` above them.
- DDL, transaction control and `SET` are utility statements, not plan nodes.
- Later nodes of the same algebra: `Window`, `RecursiveCte`, right and full joins.

**Optimizer.** Fixed stages, each a function from plan to plan:

1. simplify: constant folding, boolean simplification, type-directed comparison rewrites;
2. decorrelate `Apply`;
3. push predicates and limits down, prune projections;
4. order joins by estimated row counts (table row estimates, index range and bitmap estimates;
   distinct-value statistics once the catalog statistics layer provides them);
5. choose the access path of every `Scan` with one cost model. The alternatives are properties
   of one physical scan: primary-key point, point set and range, table scan, ordered-index
   range and `IN`, bitmap, JSON-path bitmap, full-text top-K, index extremes, index count;
6. enforce order and limit: drop a `Sort` the access path already provides, fuse `Sort` and
   `Limit` into top-K;
7. check: schema, types and ordering of every node; a failure is an internal error, never a
   wrong result.

**Physical plan.** Pipelines of sources, transforms and sinks ([ADR-0078](0078-physical-execution-is-push-pipelines-of-sources.md)). Scan-level work the
engine does today (filters, aggregates and dictionary kernels inside the column scan) is a
capability the scan source declares and stage 5 prices; it is not a separate route.

**Plan cache.** One engine-wide cache keyed by statement text, parameter types and catalog
version, holding the optimized plan. A choice that depends on a parameter value (range width,
`IN` list length) is stored as alternatives and resolved at execution. A primary-key point
read through the cache must stay as fast as today's dedicated path.

**Storage.** `rizzdb-exec` defines a narrow `Storage` trait: scan with an access-path
descriptor and projection, point reads, estimates, and the write operations of DML. Virtual
tables implement the scan part. It replaces `Reader`.

## Alternatives considered

- **Grow `rizzdb-query` in place:** the old routes would share modules with the new ones, and
  an old-versus-new differential oracle needs both engines side by side until the switch.
- **A cascades-style optimizer with rule search:** more plans explored than the statements
  justify today; fixed stages are testable one by one and can host a search inside stage 4.
- **Access paths as distinct logical nodes:** that is today's ten `Scan` variants; every
  rewrite has to know each of them.
- **DML outside the algebra:** `INSERT ... SELECT` and `UPDATE ... FROM` would again need their
  own filter, join and limit code.

## Consequences

- Incremental slices add nodes and operators to one tree; no slice adds a route.
- `LogicalPlan`, `Plan`, `BoundExpr`, the name-matched function dispatch and `Reader` are
  deleted at the switch.
- The explicit query context every stage and operator takes is [ADR-0080](0080-explicit-query-context-one-memory-reservation.md)'s subject.
- To revisit: distinct-value statistics for stage 4, and whether stage 4 needs a search.

*Current specification:* [Query Execution](../internals/query-execution.md).
