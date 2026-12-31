# ADR-0066 — Frontend query limits table and iterative SqlExpr drop

- **Status:** accepted
- **Created:** 2026-12-14
- **Amended by:** [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)
- **Related:** [ADR-0062](0062-unified-sql-binder-slotid-ir-and-typecoercion.md), [ADR-0064](0064-by-construction-decode-bounds-execctx-memory.md)

## Context

Blind audits kept finding stack overflows and quadratic blowups in the SQL frontend one construct
at a time (array casts, height across subqueries, thousands of CTEs, chained semi joins,
repeated `RETURNING *`). Each fix added one more `if n > MAX_X` with its own wording in the
lexer, parser, binder, describer or executor, so a new construct had no single place that said
which bounds exist, and the same limit was compared with `>` in one file and `>=` in another.

## Decision

- `crates/rizzdb-sql/src/limits.rs` holds the frontend's limits as one enum, `Limit`
  (tokens, identifier bytes, parameter index, expression depth, tree height, arithmetic chain,
  AST nodes, columns, table constraints, CTEs, joins per `FROM`). `Limit::max` is the table;
  `Limit::check(n, subject)` is the only comparison and words every error the same way
  ("{subject} exceeds maximum {what} ({max})", `InvalidQuery`).
- Production code in `rizzdb-sql`, `rizzdb-query` and `rizzdb-server` never names a `MAX_*`
  limit constant outside `limits.rs`; `cargo xtask check-disallowed` enforces it. The
  constants stay public in `rizzdb_sql::limits` for tests.
- `SqlExpr` drops its tree with an explicit stack, so a tree's drop does not recurse however
  tall the tree is. Subqueries drop as their own trees; their nesting is bounded by
  `Limit::ExprDepth`.
- `LogicalPlan` keeps its derived drop: it is built from a bound statement whose joins are
  bounded by `Limit::Joins`, and every pass over it (the rewrite passes, physical planning)
  recurses through the same depth, so an iterative drop would not raise the bound.
- `combine_conjuncts` has one implementation (`rizzdb_sql`), which builds balanced trees.

## Alternatives considered

- **A per-statement guard object threaded through every walker:** heavier, and the walkers
  that remain are slated for deletion by the single binder; the table bounds their input.
- **Iterative drop for `LogicalPlan` too:** `Drop` on an enum forbids moving fields out by
  pattern, which every rewrite pass does; it buys nothing while the passes recurse.

## Consequences

A new syntactic construct adds a variant to `Limit` (and a row to its sweep test) instead of a
local `if`. Errors from different limits read alike. If a future pass builds plans deeper than
SQL input allows, plan drop and the passes need an explicit stack together.

## Amendments

### 2026-12-27

Extended recursion safety and obligation enforcement across all untrusted AST, JSON, expression
evaluation, and storage state-machine boundaries:

- **Workspace `unused_must_use = "deny"` and `DropBomb` (`rizzdb_core::DropBomb`):** Enabled
  `unused_must_use = "deny"` in the root `Cargo.toml` and added `#[must_use]` + debug/test
  `DropBomb` guards (zero-sized no-ops in release builds) to `FlushJob`, `Compaction`,
  `ComponentFiles`, and `StagedSegmentCheckpoint` so dropping an armed obligation without
  finishing, taking files for retirement, or aborting fails loudly in debug and DST runs. Fixed a
  real mid-flush table-drop orphan path in `FlushState::drop` by retiring any in-flight `FlushJob`
  files through `RetireQueue`.
- **Explicit `DepthBudget` (`rizzdb_core::DepthBudget`):** Threaded a small `Copy` `DepthBudget`
  across JSON parsing/shredding/merging (`json/parser.rs`, `json/mod.rs`), core `Expr` binding
  (`ast.rs`), SQL parsing (`Parser::with_depth`, preserving `Limit::ExprDepth.check` error wording),
  SQL binding (`SqlBinder::with_depth`, `resolve_named_window`), row evaluation
  (`eval_row_with_budget`), and vectorized compilation/evaluation (`compile_typed_expr_hint`,
  `eval_column_with_budget`).
- **Iterative `Drop` across all expression trees:** Extended iterative heap-stack `Drop` from
  `SqlExpr` to `Expr`, `BoundExpr`, `TypedExpr`, and `CompiledExpr`, and converted `contains_agg`,
  `contains_srf`, `contains_window`, `may_error`, `row_evaluable`, `conjuncts`, `push_conjuncts`,
  `for_each_conjunct`, and `BoundExpr::columns` to explicit heap stacks.
- **`xtask` recursion-budget lint (`tools/xtask/src/lint/recursion_rules.rs`):** Added a
  fixture-verified `cargo xtask check-disallowed` rule scanning AST/JSON/SQL/eval modules so every
  direct or intra-file mutually recursive function must either pass through a `DepthBudget` guard
  on every cycle or carry an auditable `// recursion-bounded: <reason>` marker.

### 2026-12-15 — [ADR-0080](0080-explicit-query-context-one-memory-reservation.md)

Enforces `Limit::TreeDepth` and iterative `Drop` across post-frontend plan and expression rewrites.

### 2026-12-28 — [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)

Adds `MAX_WINDOWS` to `xtask` `query_limits` (`LIMIT_CONSTS`) enforcement.
