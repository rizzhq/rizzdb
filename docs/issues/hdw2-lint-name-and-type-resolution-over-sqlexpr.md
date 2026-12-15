---
id: ISS-hdw2
title: "Lint name and type resolution over SqlExpr outside the binder"
status: done
priority: P1
milestone: MS-0032
depends: [ISS-kff7, ISS-ft80, ISS-xdq4, ISS-zkp7, ISS-xyhn, ISS-29pn]
created: 2026-12-14
adrs: [ADR-0076]
closed: 2026-12-15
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

## Outcome

- New `ast-names` rule in `cargo xtask check-disallowed` (`tools/xtask/src/lint.rs`, fixture
  `tests/fixtures/ast/names.rs`, 8/8 flagged): outside `rizzdb-sql`, production code may not
  match or build `SqlExpr::Column`, `SelectItem::{Column, QualifiedWildcard, Agg}` or
  `OrderTarget::{Col, Agg}` with a payload, nor read `.column_aliases`, without a
  `// ast: <why>` marker. It scans every crate's `src` but `rizzdb-sql` (282 files).
- 14 remaining sites carry markers: 3 statements built for the binder (DML target scans), 7
  byte estimates of a statement, 2 parameter-substitution copies, 2 sides of the catalog OID
  literal shim (`ISS-g946`).
- The JSON dot-path rewrite over the AST (`rewrite_json_dot_paths`, ~200 lines in
  `describe.rs`, called before binding from `rizzdb-query` and the describer) is gone: the
  binder resolves `json_col.key` and `json_col.a.b` itself, now also when the strict lookup of
  the qualified name fails and in `ORDER BY` (test `json_dot_paths_bind_in_every_clause`). The
  new binder branches sit in `#[inline(never)]` helpers so `bind_expr_inner`'s frame does not
  grow (the deep-chain stack tests caught the first version).
- ADR-0076 records the rule; `docs/architecture.md` names it and the row binder.
- Perf vs `3993b81a` (callgrind, 8 SELECT shapes): −11.6% to +1.2%, within noise.

