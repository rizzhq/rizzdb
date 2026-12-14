---
id: ISS-062p
title: "Fix P0 defects from the MS-0032 closeout blind audit"
status: done
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-14
adrs: [ADR-0058]
closed: 2026-12-14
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

## Outcome

All eight P0s are fixed. Each has a regression test that fails without its fix (commits
`fa3d33d`, `b58670d`).

1. **Memo collision:** the memo and the input cache are keyed by the binder's `ScopeId`, and
   evaluation no longer clones children.
2. **HAVING alias:** aliases are resolved only for names that are not input columns, and never
   inside aggregate arguments.
3. **SUM type:** integer `SUM` is `int8`. A total past `i64` fails with `22003`; one that passes
   `i64` only on the way is exact. ADR-0058 is amended (user decision). Matching
   `sum(bigint) → numeric` needs the declared column width in typing (ISS-hn93, MS-0034).
4. **Join aggregates over pgwire:** a join never takes the streaming fast path. A streamed
   join aggregate equals the materialized one.
5. **Untyped parameters:** a parameter nothing types is described as text, as PostgreSQL does.
   `COALESCE`/`GREATEST`/`LEAST`/`NULLIF`/`CASE` give unknown parameters their common type.
6. **Stale statement:** a statement keeps its result shape. Describe and Bind fail with `0A000
   cached plan must not change result type` once DDL changes it.
7. **Correlated executor memory:** body rows, groups, DISTINCT, join products and relations
   are charged as they are built and released per scope.
8. **Aggregate argument batches:** evaluated argument and key columns are reserved per batch.
   `eval_row_column` charges each value.

Also fixed:
- **Audit D2 finding (P1):** a `DROP INDEX` committed after planning made SQL statements fail
  with XX000. They now fall back to a table scan like `execute` (`879dfc4`).
- **Two nightly failures on the milestone branch:**
  - The pg-compat join aggregates failed (fix 4 above).
  - The rizzdb-sqlbench pool-cap test was wrong: its cross join shares the scanned dictionary
    and needs about 70 KB. It now concatenates, so the strings are real (`44b7921`).

The P1/P2 findings are filed as ISS-tvpm, ISS-yryk, ISS-neax, ISS-0x2n and ISS-vper. The review
is triaged.

Gates on `b58670d`: pre-push 8/8 (1598 tests), release differentials (356). The audit
reproducers for 7 and 8 end in `OutOfMemory` near the 64 MB pool (peak RSS 38–193 MB), and the
D2 race had 0 failures in 340,000 queries.
