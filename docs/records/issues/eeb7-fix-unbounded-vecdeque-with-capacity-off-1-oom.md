---
id: IS-eeb7
title: "Fix unbounded VecDeque::with_capacity(off + 1) OOM/overflow in spilled LAG window evaluation"
status: planned
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-25
---

# IS-eeb7 — Fix unbounded VecDeque::with_capacity(off + 1) OOM/overflow in spilled LAG window evaluation

## Goal

Eliminate the executor/window spill-bound bypasses found in
[`2026-12-25-bars-baseline.md`](../reviews/2026-12-25-bars-baseline.md) (Findings #1, #2, #8)
and prevent future operator spill blind spots by construction:

1. **P0 (`exec-subq`):** Replace the uncapped, unmetered `VecDeque::with_capacity(off + 1)` ring
   in `eval_spilled_lag_lead` (`crates/rizzdb-exec/src/window/eval.rs:686-726`) with a two-reader
   streaming lag cursor (mirroring `LEAD`, clamping `off.min(m)`, eliminating `off + 1` overflow
   on `i64::MAX`, and polling `check_cancel()` in both advance loops).
2. **P1 (`exec-subq`):** Meter `MonotonicDeque` (`crates/rizzdb-exec/src/window/sliding.rs:112-161`)
   through `Reservation` (removing its unbacked `// mem-bounded:` bypass) and add `check_cancel()`
   in `eval_spilled_value_nav` / `eval_spilled_agg`.
3. **P1 (`exec-core`):** Gate `PreAggJoin::should_use()` (`crates/rizzdb-exec/src/pre_agg_join.rs:217-243`)
   on soft `try_reserve` with fallback to Grace hash join + spilled aggregate under tight budgets.
4. **Permanent prevention:** Expand `spill_oracle_harness` with a compile-time exhaustive `match`
   over every `WindowFunc` variant (no `_ =>` wildcard) covering spilled `LAG`/`LEAD` (including
   large/`i64::MAX` offsets), sliding `MIN`/`MAX`, `RANGE`/`GROUPS`, `WITH RECURSIVE ... UNION`,
   and tight-pool `PreAggJoin`.

## References

- `docs/records/reviews/2026-12-25-bars-baseline.md` (Findings #1, #2, #8).
