---
id: ISS-6gqb
title: "A single SQL statement aborts or pins the server: IN-subquery stack overflow, parameter-number allocation, unmetered operators, type-mismatch panics, no statement deadline"
status: planned
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-w2e6
created: 2026-12-09
---

# ISS-6gqb — A single SQL statement aborts or pins the server: IN-subquery stack overflow, parameter-number allocation, unmetered operators, type-mismatch panics, no statement deadline

## Goal

Eliminate every single-statement process abort, connection-thread panic, unbounded allocation,
and uninterruptible CPU pin reported by Fable ([findings C1–C5, E1](../reviews/2026-12-09-fable.md))
and Carbon ([findings D8.1–D8.3, D9](../reviews/2026-12-09-carbon.md)):

- **C1 / Carbon D8.2:** Compile `v IN (SELECT ...)` into a hash set / semi-join instead of a
  left-deep `SqlExpr::Or` chain (which overflows the thread stack at ~15k–20k rows), and still
  bind/type-check the LHS expression when the subquery returns 0 rows.
- **C2 / Carbon D8.1:** Cap `$N` parameter indices (`<= 32,767`) during lexing/parsing so
  `SELECT $2000000000` returns a clean error instead of aborting on allocation failure.
- **C3 / Carbon D9 (`QueryMemoryPool` & `Txn::writes` enforcement):**
  - Unify `join.rs` onto `QueryMemoryPool` (remove hardcoded 64 MiB split-brain) and charge
    probe/cross-join output incrementally before allocating M×N vectors.
  - Wire unmetered operators (`fts_pushdown.rs`, `expr_eval.rs` fallback agg & `JsonSubcolPlan`,
    `PkRangeFastPath`) into `QueryMemoryPool`, and add per-stage release/refund accounting so
    multi-stage queries with small live working sets do not falsely fail.
  - Bound `Txn::writes` early (before acquiring `CommitSection`, fixing E1) and implement
    metadata-level `TRUNCATE TABLE` so truncating a large table does not buffer 1M tombstones and
    fail with `TransactionTooLarge`.
- **C4 / Carbon D8.3:** Check `same_type` before `Value::sql_cmp` in `expr_eval.rs` (`NULLIF`,
  `CASE`, `COALESCE`, fallback `MIN`/`MAX`/`ORDER BY`); contain session panics via `catch_unwind`
  and decrement `connections_active` reliably on unwind.
- **C5 / Carbon D9:** Thread a cooperative statement deadline and client-disconnect cancellation
  token through execution loops, and replace $O(N^2)$ `Vec::contains` in fallback `SELECT DISTINCT`
  with hashed deduplication.

When this closes: no statement text, parameter index, or join/distinct/truncate shape can abort
the process, panic a session thread, bypass `QueryMemoryPool`, or run indefinitely without a
deadline; deterministic fast/suite regression tests cover every case above.
