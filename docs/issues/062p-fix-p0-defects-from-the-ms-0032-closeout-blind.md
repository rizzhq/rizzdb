---
id: ISS-062p
title: "Fix P0 defects from the MS-0032 closeout blind audit"
status: in-progress
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-14
adrs: [ADR-0058]
---

# ISS-062p — Fix P0 defects from the MS-0032 closeout blind audit

## Goal

The blind 4-domain Red-Team audit on `c0f26a2` (the MS-0032 closing candidate) confirmed these
P0 defects; each gets a fast regression test, and its class is swept before it is patched.

1. **D3 correlated-subquery cache collision** (`subquery/bound_exec.rs`): the memo and input
   caches key a subquery by its address, and the generic evaluation branch clones children,
   so two subqueries under an operator (`(SELECT SUM ...) + 0, (SELECT COUNT(*) ...) + 0`)
   share rows.
2. **D3 `HAVING` alias capture** (`rizzdb-sql/src/grouping.rs`): a `SELECT` alias replaces a
   `HAVING` name that is an input column, also inside aggregate arguments.
3. **D3 `SUM(int8)` type depends on the data**: described as `int8`, executed as numeric on
   overflow; the extended binary protocol sends a wrong value.
4. **D3 aggregates over a join fail through pgwire**: the streaming entry point plans every
   join as a streaming join tree, which rejects aggregates.
5. **D4 untyped parameters**: a `$n` whose type is not inferred is described as one type
   (often `int8`) and sent as text bytes; binary-mode drivers read wrong values.
6. **D4 prepared statement after DDL**: Execute keeps sending rows under a stale
   RowDescription when DDL changed the result shape (PostgreSQL: `0A000 cached plan must not
   change result type`).
7. **D1 correlated executor memory**: projected rows, groups, DISTINCT/sort state and join
   products in `bound_exec.rs` grow without charges to the query memory pool.
8. **D1 aggregate argument batches**: `vec_agg.rs` evaluates aggregate arguments for a whole
   batch (1M rows from `generate_series`) without charging the pool.

P1 findings of the audit are filed as their own issues. The audit report and reproducers are
in `docs/reviews/2026-12-14-claude.md` and `docs/reviews/2026-12-14-claude/`.
