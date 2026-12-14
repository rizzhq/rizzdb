---
id: ISS-h7w8
title: "Plain statements plan from the one bound statement; the logical binder is deleted"
status: planned
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
---

# ISS-h7w8 — Plain statements plan from the one bound statement; the logical binder is deleted

## Goal

A `SELECT` on the typed path is still bound twice, by two binders with two typing rule sets:
- `SqlBinder` (`rizzdb-sql/src/ir.rs`) with `TypeCoercer` binds it for the typed checks, the
  aggregate plan and the expression operators;
- the logical binder (`rizzdb-sql/src/binder.rs`, 947 lines) binds the plain part again into
  a `LogicalPlan`, with its own strict typing (no implicit casts, ADR-0010/ADR-0026 era).

On top of that, `compile_order_keys` binds the whole statement again, and `compile_expr` binds
each expression item again. ISS-sq0b brought short statements back to the `046e439` figures
by removing copies (ADR-0072) and the pushdown page re-plan, not by binding once. The double
binding costs about 10–15k instructions per short statement (`binder::bind_select` plus
`BindScope::from_table`, which copies every column name twice). It also keeps two places where
a scoping or typing rule can diverge, the pattern MS-0032 exists to remove.

When this issue closes:
- `LogicalPlan` lowers from the coerced `BoundSelect`.
- Order keys and expression items compile from that same bound statement's slots.
- `binder.rs` is deleted.
- Every short statement in the ISS-sq0b set costs no more instructions than it does after
  ISS-sq0b.
