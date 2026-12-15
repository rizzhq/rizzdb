---
id: ISS-zrk8
title: "Final types after bind, parameters in the IR, AST private to rizzdb-sql"
status: planned
priority: P1
milestone: MS-0038
depends: []
created: 2026-12-15
---

# ISS-zrk8 — Final types after bind, parameters in the IR, AST private to rizzdb-sql

## Goal

Result types are corrected from runtime values (`reconcile_*`), parameters are substituted into a cloned AST on every execution, and about 30 functions outside `rizzdb-sql` still take the AST. Make every bound expression carry a concrete type, keep parameters as `Param` nodes so a statement binds once, and stop exporting the AST ([target architecture](../target-architecture.md) principles 1 and 2).
