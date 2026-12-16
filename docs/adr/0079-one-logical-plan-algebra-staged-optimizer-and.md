---
id: ADR-0079
title: "One logical plan algebra, staged optimizer and physical plan in rizzdb-exec"
status: accepted
created: 2026-12-15
issues: [ISS-7zqe, ISS-zrk8, ISS-kwcs, ISS-rsr8, ISS-b98m, ISS-k3xb, ISS-91rr, ISS-dhc0, ISS-zsh6]
---

# ADR-0079 — One logical plan algebra, staged optimizer and physical plan in rizzdb-exec

## Context

ADR-0077 sets one plan and one executor as the target; this ADR fixes their shape for MS-0038.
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
   distinct-value statistics when MS-0037 or later provides them);
5. choose the access path of every `Scan` with one cost model. The alternatives are properties
   of one physical scan: primary-key point, point set and range, table scan, ordered-index
   range and `IN`, bitmap, JSON-path bitmap, full-text top-K, index extremes, index count;
6. enforce order and limit: drop a `Sort` the access path already provides, fuse `Sort` and
   `Limit` into top-K;
7. check: schema, types and ordering of every node; a failure is an internal error, never a
   wrong result.

**Physical plan.** Pipelines of sources, transforms and sinks (ADR-0078). Scan-level work the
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
  MS-0038's old-versus-new oracle needs both engines side by side until the switch.
- **A cascades-style optimizer with rule search:** more plans explored than the statements
  justify today; fixed stages are testable one by one and can host a search inside stage 4.
- **Access paths as distinct logical nodes:** that is today's ten `Scan` variants; every
  rewrite has to know each of them.
- **DML outside the algebra:** `INSERT ... SELECT` and `UPDATE ... FROM` would again need their
  own filter, join and limit code.

## Consequences

- MS-0038's slices add nodes and operators to one tree; no slice adds a route.
- `LogicalPlan`, `Plan`, `BoundExpr`, the name-matched function dispatch and `Reader` are
  deleted at the switch.
- The explicit query context every stage and operator takes is ADR-0080's subject.
- To revisit: distinct-value statistics for stage 4, and whether stage 4 needs a search.

## Amendments

### 2026-12-15, ISS-zrk8

The input contract is in place in `rizzdb-sql` (`bound.rs`):

- `parse(sql) -> Parsed` is opaque (`param_count`, `returns_rows`, `kind() -> StatementKind`);
  `bind(&Parsed, catalog, param_hints) -> BoundStatement`. A `SELECT` binds to
  `BoundStatement::Query(BoundQuery { select, params, columns })`; other statements bind to
  `Other(kind)` until their slices give them a bound form.
- Parameters stay `Param` nodes. A parameter that neither a hint nor its context types is
  `Text`, an untyped `NULL` takes its context's type (`Text` where there is none), as
  PostgreSQL resolves `unknown`. `bind` binds twice when there are parameters, so a parameter
  typed by a later occurrence is typed at every occurrence and in the nodes above it.
- `check_final_types` rejects a node without a concrete type, and an output column whose
  expression's type differs from the column's. A `UNION` arm's same-scale decimal of lower
  precision gets an explicit cast to the column's type.
- The parser's types are reachable only as `rizzdb_sql::ast` (hidden). `cargo xtask
  check-disallowed` (`ast-module`) rejects that path outside `rizzdb-sql` and `rizzdb-query`,
  test code included. The old engine leaves the allowlist when it is deleted. The facade
  recognizes transaction control by `StatementKind`.

### 2026-12-15, ISS-kwcs

- Join order (stage 4) is resolved at execution, like the access path: the plan holds each
  table's single-table plan (its pushed conjuncts and carried columns, which do not depend on
  the order) and the conjuncts between tables. A chain of inner joins starts from the table
  with the fewest estimated rows and then adds, each time, the connected table that keeps the
  fewest rows, a key's distinct values counted as its table's rows until statistics provide
  them. An outer join keeps the statement's order. A cached plan so follows the tables' growth.
- The first join picks its sides at execution too: a small side (at most 1024 rows) reads the
  keyed side (its one-column primary key or an index's first column) by its keys (a lookup
  join); otherwise the larger side streams and the other is hashed. `ORDER BY` the first
  table's columns with a constant `LIMIT`, every join keyed by a primary key, reads the first
  table in order a window at a time.
- Semi and anti joins stay on the old engine until the `Apply` decorrelation slice.

### 2026-12-15, ISS-rsr8

- Subqueries are not a separate executor. A `WITH` reference becomes the derived table of its
  item, planned where it is read; a derived table, a table function and a `UNION` (its arms one
  source, deduplicated up to the last arm without `ALL`) are plan sources like a table.
- A subquery that reads no outer row runs once per execution, before its statement: its value
  (a scalar, a truth value, an `IN` set, an array) replaces it and the statement is planned
  with those values, so access paths see them as constants.
- A correlated `[NOT] EXISTS` or `IN` that is a `WHERE` conjunct becomes a semi- or anti-join
  with a derived table of the subquery's `FROM` columns (through its conjuncts that read no
  outer row); its correlated conjuncts are the join's `ON`. A subquery that groups,
  aggregates or limits is not rewritten.
- Every other correlated subquery is applied: the statement's `FROM` rows (through its other
  conjuncts) become a derived table followed by a column per subquery, computed once per
  distinct value of the outer columns it reads, which are parameters after the statement's
  own; the statement's clauses read those columns. In an aggregating statement the
  subqueries apply to the aggregation's rows and read its grouped columns.
- Not applied, so still on the old engine: a subquery under `CASE`, `AND` or `OR` (evaluated
  only where the branch is taken), an aggregate of outer columns in a subquery (an aggregate of
  the outer statement), a correlated subquery inside an aggregate's argument, and a correlated
  `IN` outside a `WHERE` conjunct.

### 2026-12-15, ISS-b98m

- `INSERT`, `UPDATE` and `DELETE` bind to their own bound statements: the target rows of
  `UPDATE` and `DELETE` are a `SELECT *` of the table through the statement's `WHERE`, planned
  like any query; the row clauses (`SET`, `VALUES`, `ON CONFLICT`, `RETURNING`, the table's
  `CHECK`s and defaults) bind over the table's row. A bare parameter assigned to a column takes
  the column's type.
- The write node reads its child plan whole before the first write (a statement never sees its
  own writes), finds each target row by its primary key, or in a keyless table by its whole
  row (equal rows are interchangeable), and writes through `storage::Writer`, the one write
  interface of the new engine. `RETURNING` is a projection of the written rows.
- The node enforces what the old engine did, in the same order: each row is completed with
  defaults, bounded to its column types and checked (`CHECK`, then storage invariants) before
  an `ON CONFLICT` probe; `DO UPDATE` may change a row once per statement. Referential
  integrity is the engine's own: written child rows are checked once all the statement's rows
  are written, and parent deletes and key changes apply `RESTRICT`, `NO ACTION`, `CASCADE` or
  `SET NULL`, recursively to a bounded depth.
- In test builds a covered write runs on the new engine in a savepoint rolled back before the
  old engine runs it; their results and the rows the new engine wrote, read back by primary key,
  must agree.

### 2026-12-16, ISS-k3xb

- The virtual `pg_catalog` and `information_schema` views are scan sources of the new engine:
  `rizzdb-query` wraps the transaction in a `Storage` that materializes a view's rows from the
  statement's catalog snapshot as one batch (no indexes, no estimates) and forwards every other
  table to the transaction. Joins, filters, aggregates and subqueries over views are the
  engine's ordinary nodes; there is no catalog-specific planning.
- Catalog functions (`pg_get_constraintdef`, `pg_get_indexdef`, `to_regclass`, `::regclass` and
  the like) are a `QueryCtx` capability: the caller installs a function table built over an
  explicit catalog snapshot (`QueryCtx::with_catalog_funcs`), so they never read thread-local
  state. A plan reports whether it calls one (`calls_catalog`), and only such plans pay for the
  snapshot.
- Binding rule: `CatalogLookup::oid_column(table, column)` names object-identifier columns. A
  quoted integer compared with such a column binds as an integer, as PostgreSQL's `oid` type
  reads it; every other column keeps strict comparison typing.
- Writes that read a view or call a catalog function stay on the old engine (they have no
  differential), and so do writes that read the clock.

### 2026-12-16, ISS-91rr

- A correlated subquery under `CASE`, `AND` or `OR` is applied with a guard: the conditions
  under which the evaluator's short circuit reaches it (earlier `WHEN`s not true and its own
  true; `AND`'s left operand not false; `OR`'s not true). The apply runs it only for rows where
  the guard holds and yields `NULL` elsewhere, so a subquery that errors for rows whose branch is
  not taken never runs for them. A condition that itself holds a subquery is no guard: that
  shape stays uncovered.
- A correlated `[NOT] IN` outside a `WHERE` conjunct is applied: the subquery's rows are read
  once per distinct outer value and the input row's left operand tested against them with
  `IN`'s three-valued rules.
- A correlated subquery inside an aggregate's argument reads the aggregated rows: it is pulled
  below the aggregation like any row's subquery. One outside every aggregate reads the groups.
- A `UNION` arm with a correlated subquery is a derived table of its own; a `WITH` item read
  from a statement nested below the one that defines it has its outer reads shifted by the
  nesting between them.
- Rules both engines raise come from one place: an aggregate of outer columns only in a
  subquery is `Unsupported` (`rizzdb_exec::check_outer_aggregates`), and an ungrouped column
  read by a subquery of a grouped statement is the binder's grouping error, raised at prepare.

### 2026-12-16, ISS-dhc0

- An unprepared `UPDATE` or `DELETE` shares its plan with every write of the same shape: the
  integer, text and boolean literals it compares a column with (in its `WHERE` conjunctions
  and disjunctions) and the literals it assigns become parameters after the statement's own,
  and the shape is bound and planned once per catalog version and parameter types. A shape is
  kept only when binding types each such parameter as its literal's own type, so the plan reads
  the value as the literal statement would; any other shape binds its literals as before. The
  old-versus-new write differential runs the shared plan.
- A write's target rows carry the row ids their read found: a single-table target plan (no
  sort, `DISTINCT`, offset, limit or full-text calls) hands its rows' ids to the write, which
  looks rows up by primary key only for other plans.
- `prepare_write` takes the bound statement by value, so planning a write copies no bound tree.

### 2026-12-16, ISS-zsh6

The syntax tree is private to `rizzdb-sql`: the hidden `rizzdb_sql::ast` module is gone, the
parser's types are `pub(crate)`, and the `ast-module` check that stood in for this is deleted.
What the execution layer needs comes out of `Parsed` without the tree:

- `kind()`, `returns_rows()`, `param_count()` and `explained()` for dispatch;
- `utility()`: DDL and maintenance statements as plain data (`rizzdb_sql::utility::Utility`,
  with `CreateTable`, `CreateIndex`, `AlterTableOp` and `ParsedForeignKey`);
- `estimated_bytes()` for memory budgets, and `literals_as_params()`, the shape that unprepared
  `UPDATE`/`DELETE` statements share a plan by;
- `describe::describe(catalog, &Parsed, hints)`, and `row_bind`'s `bind_sql`, which parses and
  binds a stored `DEFAULT` or `CHECK` expression.

Functions of the binder that took syntax tree nodes are `pub(crate)`; those only the old engine
called are deleted.
