---
id: ISS-7zqe
title: "ADR: one logical plan algebra and operator tree for every statement"
status: done
priority: P1
milestone: MS-0036
depends: [ISS-pygb]
created: 2026-12-15
adrs: [ADR-0079]
closed: 2026-12-15
---

# ISS-7zqe — ADR: one logical plan algebra and operator tree for every statement

## Goal

About 16 execution routes exist between the bound statement and rows, each with its own filter, sort and limit code. Write the ADR that fixes the logical algebra (nodes, DML and subqueries as nodes), the optimizer stages, the physical operator interface and the crate that holds them ([target architecture](../target-architecture.md) section 3), precise enough that the `MS-0038` slices need no further design decision.

## Outcome

ADR-0079 fixes the query engine MS-0038 builds:

- **Crate:** `rizzdb-exec` replaces `rizzdb-query`; entry `prepare` / `execute`.
- **Algebra:** sources, relational nodes, `Apply` for subqueries, DML as nodes over a child plan;
  DDL, transaction control and `SET` stay utility statements.
- **Expressions:** one typed `Expr`, functions by `FuncId` from a registry, one vectorized
  evaluator.
- **Optimizer:** seven fixed stages ending in a plan checker; access paths are alternatives of one
  physical scan priced by one cost model.
- **Physical plan:** the pipelines of ADR-0078.
- **Plan cache and storage:** one engine-wide cache keyed by text, parameter types and catalog
  version; a narrow `Storage` trait replaces `Reader`.

The inventory behind it counted about 25 routes (the issue's goal says about 16), six expression
evaluators and about 72 name-matched function arms.
