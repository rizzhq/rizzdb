---
id: IS-eeb7
title: "Fix unbounded VecDeque::with_capacity(off + 1) OOM/overflow in spilled LAG window evaluation"
status: done
priority: P0
milestone: MS-0049
depends: []
created: 2026-12-25
closed: 2026-12-25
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
- `refs/postgres/src/backend/executor/nodeWindowAgg.c` (`tuplestore_alloc_read_pointer`,
  `WinGetFuncArgInPartition`).
- `refs/datafusion/datafusion/execution/src/memory_pool/mod.rs`, `pool.rs`.

## Outcome

Delivered as specified:

1. Replaced the uncapped, unmetered `VecDeque::with_capacity(off + 1)` in `eval_spilled_lag_lead`
   (`crates/rizzdb-exec/src/window/eval.rs`) with a two-reader $O(1)$-RAM streaming lag cursor
   clamping `off.min(m)`, handling `NULL`, negative, `0`, and `i64::MAX` offsets without overflow
   or OOM, and polling `check_cancel()` in every advance and emit loop. Also added streaming
   spilled `NTH_VALUE` and peer-group `LAST_VALUE`, fixed `i.saturating_add(n_fol).saturating_add(1)`
   in `eval_spilled_sliding_rows_ring`, and polled `check_cancel()` across `eval_spilled_ranking`,
   `eval_spilled_value_nav`, and `eval_spilled_agg`.
2. Metered `MonotonicDeque` (`crates/rizzdb-exec/src/window/sliding.rs`) through `Reservation`
   (charging queued `Value` bytes and backing ring capacity, shrinking on eviction, and removing
   the unbacked boilerplate `// mem-bounded:` marker).
3. Gated `PreAggJoin::should_use()` (`crates/rizzdb-exec/src/pre_agg_join.rs`) on soft
   `Reservation::try_grow` + remaining-budget headroom and added defense-in-depth `try_run`
   fallback (with per-batch scan headroom in `prescan_dim` and `try_grow` in `run_reagg`) to fall
   back cleanly to Grace hash join + spilled `HashAggregate` under tight budgets.
4. Expanded `spill_oracle_harness` (`crates/rizzdb-query/tests/spill_oracle_harness/mod.rs`) with
   a compile-time exhaustive `match` over every `WindowFunc` variant (no `_ =>` wildcard) covering
   spilled `LAG`/`LEAD` (including `i64::MAX`, negative, and `NULL` offsets), sliding `MIN`/`MAX`
   (`MonotonicDeque`), `RANGE`/`GROUPS`, `WITH RECURSIVE ... UNION`, both `should_use` and
   `try_run` tight-pool `PreAggJoin` fallbacks, and metered `MonotonicDeque` budget enforcement.
   Added live `pgwire` verification in
   `pgwire_spilled_lag_lead_large_offset_bounded_memory` (`crates/rizzdb-server/tests/suite/pgwire_extended.rs`).

Verification gate: `scripts/check-closeout.py --pre-push` (local 1:1 parity with push `ci.yml`,
including `cargo xtask check-disallowed`, `cargo xtask health --check`, `rizzdb-query::fast`
across `Lsm` and `Column`, and `rizzdb-server::suite`).
