---
id: ISS-ft80
title: "Executors take the bound statement: single-table, join and pushdown entry points run from BoundSelect"
status: done
priority: P1
milestone: MS-0032
depends: []
split-from: ISS-xdq4
created: 2026-12-14
adrs: [ADR-0071]
closed: 2026-12-14
---

# ISS-ft80 — Executors take the bound statement: single-table, join and pushdown entry points run from BoundSelect

## Goal

The executors still take the parsed `SelectStmt` and bind it themselves: `exec_select_core`
and `exec_select_typed` (`sql/mod.rs`), `join_tree::exec_select` (`bind_join`), the FTS and
JSON pushdowns (`fts_pushdown.rs`, `json_pushdown.rs`, which analyse the AST and rewrite it to
computed columns), and the row executor (`bound_exec`, which keeps the AST beside the bound
statement for its `WITH` items and derived tables). A statement whose derived tables or
subqueries were resolved in the bound plan therefore has no executor to run on, so ISS-xdq4
cannot drop the AST rewriting.

Done when one entry point runs a `BoundSelect` (single table, join tree, aggregate, row
executor), the FTS and JSON pushdowns are chosen and rewritten on the bound statement, and
no executor binds a statement it is given. No functional regression; perf A/B against the
previous commit.

## Outcome

- **One entry point for bound statements:** `exec_select_core` binds once and runs
  `exec_bound_select`. That runs the FTS or JSON pushdown, the join tree (`join_tree::exec_bound`),
  the plain plan or the typed operators (`exec_select_with_exprs`, `vec_agg`, `bound_exec`),
  all from the `BoundSelect`. The streaming path takes the same bound statement.
- **Pushdowns on the bound statement (ADR-0071 amended):** the FTS and JSON planners analyse
  `TypedExpr` instead of the AST and resolve no names. The rewrite adds the computed columns as
  input slots after the table's live columns, and the statement runs over the virtual table
  without being bound again. The AST rewrite helpers (`rewrite_select`, name-based
  `referenced_columns`, the AST `project_final`) and the optimizer's FTS rule are deleted;
  the JSON optimizer rules take the bound statement.
- **Code:** 1,148 lines removed and 792 added in `rizzdb-query`; `fts_pushdown.rs` and
  `json_pushdown.rs` together are 744 lines shorter.
- **Verification:** pre-push (8/8, 1,598 tests) and release differentials (356) pass. A
  20,000-row JSON + full-text database ran 24 FTS / JSON statements (top-K with ties and
  `OFFSET`, aggregates, subqueries, aliases, `LIKE`, ordered top-N) with identical results
  before and after.
- **Performance (callgrind, instructions per query, against the previous commit):** FTS and JSON
  queries −0.9 % to +1.4 % (one JSON aggregate read +5.1 % then −2.9 % on a rerun); plain,
  aggregate, CTE and correlated queries −1.6 % to +0.8 %. All within noise.
- **Left to ISS-xdq4:** the statements that `subquery/mod.rs` builds as AST (derived-table and
  `UNION` materialization, correlated `FROM` rewrites in `bound_exec::exec_correlated`,
  `decorrelate`) are still bound where they are built. They go away when CTEs and derived
  tables run from the bound statement.

