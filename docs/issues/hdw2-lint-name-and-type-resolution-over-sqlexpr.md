---
id: ISS-hdw2
title: "Lint name and type resolution over SqlExpr outside the binder"
status: in-progress
priority: P1
milestone: MS-0032
depends: [ISS-kff7, ISS-ft80, ISS-xdq4, ISS-zkp7, ISS-xyhn, ISS-29pn]
created: 2026-12-14
---

# ISS-hdw2 — Lint name and type resolution over SqlExpr outside the binder

## Goal

Criterion 2 asks that each rule live in one place, enforced by a lint or module visibility,
not by review. Lints exist for join scoping (ADR-0068), `MAX_*` limits (ADR-0066) and whole-range
reads (ADR-0067). Nothing stops new code in `rizzdb-query` from resolving column names or
inferring types by walking `SqlExpr`/`SelectStmt`, which is how the duplicate scoping copies
grew.

Done when an `xtask` lint (or crate visibility of the parser AST) rejects name and type
resolution over the raw AST outside `rizzdb-sql`'s binder, with a fixture that shows it
flagged, and an ADR records the rule.
