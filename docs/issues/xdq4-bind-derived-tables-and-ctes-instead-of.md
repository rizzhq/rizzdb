---
id: ISS-xdq4
title: "Bind derived tables and CTEs instead of rewriting their AST in subquery/mod.rs"
status: planned
priority: P1
milestone: MS-0032
depends: [ISS-ft80]
created: 2026-12-14
---

# ISS-xdq4 — Bind derived tables and CTEs instead of rewriting their AST in subquery/mod.rs

## Goal

MS-0032 exit criterion 2 is not met for derived tables and CTEs. `subquery/mod.rs`
(1,578 lines) rewrites their SQL text-level AST:

- `flatten_derived_select` and `pass_through` lift a derived table into its outer query.
- `rewrite_filter_expr` and `rewrite_outer_expr` rename columns through it.
- `materialize_expr` and `resolve_table_column_aliases` look up column names themselves.

These keep a second copy of the scoping rules that the binder owns. The derived-table and
NATURAL bugs of past audits came from such copies.

Done when derived tables and CTEs are bound by `SqlBinder` and executed from the bound plan
(pushdown into a derived table, as a plan rewrite over bound expressions), the AST rewriting
helpers are deleted, and the existing derived-table/CTE corpus passes unchanged.

## Split

The executor input (ISS-ft80) and the derived-table flattening (ISS-zkp7) are separate issues.
This issue keeps the materialization: `WITH` items, derived tables, table functions and
uncorrelated expression subqueries run from the bound statement, and their results are placed
in it (a registered relation for a `FROM` item, a value or value set for an expression), so
`materialize_expr`, `materialize_table_ref` and `resolve_table_column_aliases` are deleted.
