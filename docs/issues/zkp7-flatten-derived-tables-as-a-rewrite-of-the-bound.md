---
id: ISS-zkp7
title: "Flatten derived tables as a rewrite of the bound statement"
status: planned
priority: P1
milestone: MS-0032
depends: [ISS-xdq4]
split-from: ISS-xdq4
created: 2026-12-14
---

# ISS-zkp7 — Flatten derived tables as a rewrite of the bound statement

## Goal

`pass_through`, `flatten_derived_select`, `rewrite_filter_expr` and `rewrite_outer_expr`
(`subquery/mod.rs`, about 700 lines) lift a simple derived table into its outer query by
renaming columns in the AST, so an outer filter reaches the base table's keys and indexes.
They are a second copy of the scoping rules.

Done when the same lifting is a rewrite of the bound statement (outer column bindings replaced
by the derived table's bound expressions, its filter conjoined, its input scope taken over),
the four AST helpers are deleted, and queries that filter or limit a derived table keep their
index and key reads (perf A/B against the previous commit, with `EXPLAIN` showing the same
access path).
