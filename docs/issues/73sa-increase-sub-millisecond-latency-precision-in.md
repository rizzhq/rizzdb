---
id: ISS-73sa
title: "Increase sub-millisecond latency precision in rizzdb-sqlbench"
status: done
priority: P3
depends: []
created: 2026-12-19
closed: 2026-12-19
---

# ISS-73sa — Increase sub-millisecond latency precision in rizzdb-sqlbench

## Goal

`rizzdb-sqlbench` currently reports query latencies rounded to 3 decimal places in milliseconds
(`0.001 ms` = `1 us` resolution). For sub-10 us queries such as `sql_pk_point` (~6–7 us), a single
rounding step jumps the reported latency by `+14.3%` to `+16.7%`, tripping `scripts/bench-smoke.py`'s
10% regression gate even when Callgrind instruction counts are unchanged.

Increase `rizzdb-sqlbench`'s latency output precision to at least `0.1 us` (`0.0001 ms`, 4 decimal
places for milliseconds, or full-precision JSON floats) and ensure `scripts/bench-smoke.py` and its
unit tests parse and format sub-millisecond latencies cleanly without quantization jumps.

## Outcome

Updated `ms()` in `crates/rizzdb-bench/src/bin/sqlbench.rs` from 3 decimal places (`1 us` rounding)
to 6 decimal places (`1 ns` resolution, `(d.as_secs_f64() * 1e9).round() / 1e6`), matching
`scripts/bench-smoke.py`'s 6-decimal median storage and 4-decimal (`0.1 us`) comparison display.
Added unit tests in `sqlbench.rs` (`ms_preserves_sub_microsecond_resolution`) and
`scripts/tests/bench_smoke_test.py` verifying sub-microsecond preservation without 1 us quantization
jumps. No ADR needed (local measurement formatting fix).
