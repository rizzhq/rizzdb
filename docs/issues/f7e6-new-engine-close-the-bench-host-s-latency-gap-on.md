---
id: ISS-f7e6
title: "New engine: close the bench host's latency gap on prepared point reads"
status: in-progress
priority: P1
milestone: MS-0038
depends: [ISS-d0dh]
created: 2026-12-15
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
