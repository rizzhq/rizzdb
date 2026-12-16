---
id: ISS-f7e6
title: "New engine: close the bench host's latency gap on prepared point reads"
status: done
priority: P1
milestone: MS-0038
depends: [ISS-d0dh]
created: 2026-12-15
closed: 2026-12-16
---

# ISS-f7e6 — New engine: close the bench host's latency gap on prepared point reads

## Goal

On the bench host (`engine-ab` suite, old engine against `RIZZDB_ENGINE=new` on one build),
`oltp/2d. Point read (prepared SQL)` is 12–16% slower on the new engine in four runs out of four
(1.40 µs against 1.61 µs in `engine-ab-4`), while the same run's A/A half is within 1% and the
same build on a devbox runs the new path 10% fewer instructions (callgrind over
`PreparedSql::query`, 14.8 M against 16.4 M for 2,000 reads) and equal or faster on the clock.
`fts/fts_update_docs`, an `UPDATE` loop the new engine never runs but which follows a routed
full-text query in the same process, moved by +0.6% to +68% across those runs. When this issue
closes, both are within 10% on the bench host, or the cause is shown to lie outside the engine
with a measurement that says so.

## Behavior

- Find what the host's run of the routed point read pays that a devbox's does not: a host-side
  profile of the `oltp-embedded` read loop (a bench-host suite that records `perf stat`
  counters or a `perf record` of both sides, if the image can install `perf`), compared per
  side.
- Fix the cause in the engine when it lies there, for every statement of its kind (no special
  case for the benchmark's statement).

## Tests

- `engine-ab` on the bench host: `oltp/2d` and `fts/fts_update_docs` within 10%, the A/A half
  within 10% on the same metrics.

## Outcome

The prepared point read is within 10% on the bench host; the full-text update loop is not, and
its gap now belongs to the write path.

- `engine-profile` suite added (`scripts/bench/gce_startup.py`): `perf record` (cpu-clock) of
  the `oltp-embedded` read loop on the profiling build, old and new engine interleaved twice,
  plus `perf stat` of each. `engine-profile-1` showed the new path's extra per-execution work:
  the plan memo's reference counting, parameter vectors cloned per execution, the clock and
  catalog-function walks of the plan per execution, the output column list cloned.
- Fixes, for every statement of the kind: the memoized plan runs under the memo's lock, the
  plan's calls to the clock and catalog functions are found once when it is prepared,
  parameters are borrowed when they need no coercion, a primary-key point read reads only the
  output columns (not the key the filter pins), and a bare parameter key is taken without
  evaluating an expression.
- `oltp/2d` on the bench host: +30.3% (`engine-ab-9`), +14.5% (`engine-ab-10`), **+9.7%**
  (`engine-ab-11`, 1.5937 µs against 1.7476 µs); A/A half −0.7%. **MET.**
- `fts/fts_update_docs`: **NOT MET** (+155.6% in `engine-ab-11`; A/A half +17.9%). When this
  issue was filed the new engine did not run `UPDATE`; since ISS-b98m it does, and the gap is
  its per-statement bind and plan cost, which ISS-dhc0 owns with the same gate (`dml/*` and
  `fts/fts_update_docs` within 10%).
- The A/A half of `fts/fts_update_docs` is itself outside 10% (+17.9%): the metric times 50
  updates; logged as a suggestion.
