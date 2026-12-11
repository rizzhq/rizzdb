---
id: ISS-njcv
title: "Exact DECIMAL literal parsing, statement-level transaction rollback, and reliable statement_timeout"
status: planned
priority: P1
milestone: MS-0021
depends: []
created: 2026-12-11
---

# ISS-njcv — Exact DECIMAL literal parsing, statement-level transaction rollback, and reliable statement_timeout

## Goal

Fix three high-impact correctness defects reported in
[2026-12-11-claude.md](../reviews/2026-12-11-claude.md):

1. **Exact `DECIMAL` literal parsing:** stop routing `DECIMAL` literals through `f64` (which
   silently corrupts values like `12345678901234.5678` into `.5680`); parse base-10 scaled `i64`
   directly in the lexer/binder.
2. **Statement-level atomicity in explicit transactions:** ensure a failing multi-row `INSERT` or
   `UPDATE` inside `BEGIN ... COMMIT` on embedded `Connection` rolls back its partial writes
   rather than committing them on a subsequent `COMMIT`. Also reject non-finite floats consistently,
   validate duplicate case-insensitive column names / duplicate `UPDATE` assignments, and fix
   non-boolean `WHERE` predicate coercion.
3. **Reliable `statement_timeout`:** sample wall-clock deadlines frequently enough inside joins,
   sorts, and scans so a short deadline cannot be overrun by 100×.
