---
id: ISS-n7jd
title: "Integrate adversarial black-box regression checks and eliminate CPU-speed-sensitive test flakes"
status: planned
priority: P2
milestone: MS-0030
depends: []
created: 2026-12-13
---

# ISS-n7jd — Integrate adversarial black-box regression checks and eliminate CPU-speed-sensitive test flakes

## Goal

Two verification gaps remain in the maintained test suite:

1. High-signal black-box adversarial scenarios developed during independent reviews (server FD/slot
   liveness under exhaustion, `pgwire` fuzzing, `DROP`/`TRUNCATE` crash atomicity, `UNIQUE`
   backfill concurrency, and storage bit-flip checks) currently live only as standalone scripts
   under `docs/reviews/` rather than in maintained regression suites.
2. Time-sensitive tests (wall-clock `statement_timeout`, sleep-based concurrency waits, or
   join/memory-cap races under fast `release-checked` CI runners) can flake depending on host CPU
   speed.

Promote the highest-signal adversarial black-box checks into the maintained regression suite
(fast deterministic slices where cheap, heavy runs in `nightly.yml` / `tests/slow`), and audit
timeout/sleep-based tests across the workspace to ensure they are CPU-speed-independent (using
simulated clocks or bounded-memory probes that cannot race memory limits).
