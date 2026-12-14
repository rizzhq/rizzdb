---
id: ISS-ft80
title: "Executors take the bound statement: single-table, join and pushdown entry points run from BoundSelect"
status: in-progress
priority: P1
milestone: MS-0032
depends: []
split-from: ISS-xdq4
created: 2026-12-14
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
