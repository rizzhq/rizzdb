---
id: ISS-7zqe
title: "ADR: one logical plan algebra and operator tree for every statement"
status: planned
priority: P1
milestone: MS-0036
depends: [ISS-pygb]
created: 2026-12-15
---

# ISS-7zqe — ADR: one logical plan algebra and operator tree for every statement

## Goal

About 16 execution routes exist between the bound statement and rows, each with its own filter, sort and limit code. Write the ADR that fixes the logical algebra (nodes, DML and subqueries as nodes), the optimizer stages, the physical operator interface and the crate that holds them ([target architecture](../target-architecture.md) section 3), precise enough that the `MS-0038` slices need no further design decision.
