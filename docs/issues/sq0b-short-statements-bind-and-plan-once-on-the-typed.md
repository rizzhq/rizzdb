---
id: ISS-sq0b
title: "Short statements bind and plan once on the typed path"
status: planned
priority: P1
milestone: MS-0032
depends: []
created: 2026-12-14
---

# ISS-sq0b — Short statements bind and plan once on the typed path

## Goal

Short statements on the typed path pay for binding and planning several times per statement,
and the cost stacked up over MS-0032. Measured against the baseline `046e439` (or the commit
before the issue that added it):
- ISS-gkw3: short `UNION`, CTE `UNION`, scalar-subquery and `SELECT ... WHERE id < 50`
  statements (`rizzdb-sqlbench`, 50k rows) are 5–25% slower.
- ISS-d931: `j_limit_order` costs +4.5% instructions.
- ISS-k0cf: `fts-probe` `sql_fts_topk_bm25` goes from 0.027 to 0.037 ms (callgrind: 262k →
  322k instructions per query). The rewritten statement is bound, optimized and planned over
  the pushdown's virtual table, after the FTS planner has already planned it.

Where the time goes:
- `exec_select_with_exprs` builds the scan schema and a pruned base statement.
- `compile_vec_scan` prepares a `PlainPlan`: bind, optimize, `plan_logical`.
- `compile_order_keys` binds the whole statement again.
- Every expression item is bound again in `compile_expr`.
- `LogicalPlan` and `TableDef` clones are built and dropped per statement.

When this issue closes:
- A statement is bound once, and its scan, filter, projection and order keys compile from that
  one bound plan.
- The figures above are back within the milestone's 10% same-host noise of `046e439`.

This is the work criterion 5 of MS-0032 depends on.
