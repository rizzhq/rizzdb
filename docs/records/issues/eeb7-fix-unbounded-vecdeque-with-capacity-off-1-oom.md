---
id: IS-eeb7
title: "Fix unbounded VecDeque::with_capacity(off + 1) OOM/overflow in spilled LAG window evaluation"
status: planned
priority: P0
depends: []
created: 2026-12-25
---

# IS-eeb7 — Fix unbounded VecDeque::with_capacity(off + 1) OOM/overflow in spilled LAG window evaluation

## Goal

In `crates/rizzdb-exec/src/window/eval.rs:686-726` (`eval_spilled_lag_lead`), `LAG(expr, off)` on
a spilled window partition takes an uncapped `usize` offset from `const_nonneg_int_offset`
(`crates/rizzdb-exec/src/window/frame.rs:261-267`) and unconditionally calls
`VecDeque::with_capacity(off + 1)` without clamping `off` to partition size `m`, without overflow
protection on `off + 1`, and without reserving against `QueryMemoryPool`.

A small SQL query such as `SELECT LAG(x, 1000000000) OVER (ORDER BY id) FROM t` on a spilled
partition immediately aborts the process with an unbounded allocation (and `i64::MAX` overflows
`off + 1`).

Replace the in-memory `LAG` ring in `eval_spilled_lag_lead` with a two-reader streaming lag cursor
(mirroring the `LEAD` branch with `off.min(m)` clamping and periodic `check_cancel()` in both
`LAG` and `LEAD` advance loops), and add regression coverage in `spill_oracle_harness` covering
spilled `LAG`/`LEAD` with large offsets (including `> partition_len` and `i64::MAX`).

## References

- `docs/records/reviews/2026-12-25-bars-baseline.md` (independent blind BARS audit finding #1).
