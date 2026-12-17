---
id: MS-0038
title: "One query engine: plan algebra, optimizer, operator tree"
status: in-review
created: 2026-12-15
---

# MS-0038 — One query engine: plan algebra, optimizer, operator tree

## Goal

Replace everything between the bound statement and rows with one logical plan algebra, one
optimizer and one physical operator tree ([target architecture](../target-architecture.md) section 3), built beside the current engine and
switched over at once. At its end a rule of SQL semantics, a resource bound or a type exists in
one place because no second place can be written. The design is fixed by ADR-0078 (push
pipelines), ADR-0079 (plan algebra, optimizer stages, `rizzdb-exec`) and ADR-0080 (query context).

- Final types, parameters in the IR, AST private to `rizzdb-sql` (`ISS-zrk8`).
- Old-versus-new differential oracle (`ISS-0brb`).
- Five slices: single-table plans with every access path, plan cache and streaming (`ISS-d0dh`);
  aggregates and joins (`ISS-kwcs`); subqueries, set operations and CTEs (`ISS-rsr8`); DML
  (`ISS-b98m`); system catalog (`ISS-k3xb`).
- Switch and deletion of the old routes and their lints (`ISS-zsh6`).

## Exit criteria

1. All eight issues `done`.
2. One execution entry: every statement runs through the plan and operator tree; the old routes,
   the thread-local budget and cancel plumbing and `reconcile_*` are deleted; the AST is not
   exported from `rizzdb-sql`.
3. Zero differences in the old-versus-new oracle on the commit before the switch.
4. Zero functional regressions across push `ci.yml` and full `nightly.yml`.
5. Type and value oracle and resource oracle of `MS-0037` pass on the closing commit.
6. Zero performance regressions against the activation baseline.
7. Production code of `rizzdb-sql` plus the planning and execution crates is smaller than
   `rizzdb-sql` plus `rizzdb-query` at activation (`cargo xtask count-lines`).

## Protocol

Baseline commit and line counts are recorded at activation: commit `ec95baa`; production lines
(`cargo xtask count-lines`) `rizzdb-sql` 9,578 plus `rizzdb-query` 37,631, total 47,209. Each slice closes with criteria 3
and 6 for the statements it covers. Performance: the four benchmark suites of `MS-0032` (`oltp-embedded`, `fts-probe`, `eshop-analytics`, `rizzdb-sqlbench`), same host, builds alternated, median per benchmark, a regression is more than 10% slower. While both engines exist, only P0
defects are fixed in the old one.

## Scope

In: `rizzdb-sql`, `rizzdb-query` and its successor crate, the pgwire result path and plan cache
in `rizzdb-server` and `rizzdb`, `tools/xtask`. Out: new SQL surface (`MS-0023`), spill
(`MS-0041`), parallel execution (`MS-0010`; `ISS-0019`'s join reordering is covered by
`ISS-kwcs`).
