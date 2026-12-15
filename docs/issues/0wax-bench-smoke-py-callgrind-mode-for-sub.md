---
id: ISS-0wax
title: "bench-smoke.py callgrind mode for sub-millisecond sqlbench queries"
status: planned
priority: P2
depends: []
created: 2026-12-15
---

# ISS-0wax — bench-smoke.py callgrind mode for sub-millisecond sqlbench queries

## Goal

Wall-clock A/B on a cloud devbox cannot decide a 10% threshold for sub-millisecond queries:
the same binary measured `sql_pk_in_50` at 0.16 and 0.30 ms in runs minutes apart, and a
5-round interleaved `scripts/bench-smoke.py --baseline-bin-dir` A/B flagged +16% to +37% where
callgrind showed −0.9% to +3.1% instructions. When this closes, `bench-smoke.py` has a mode
that measures the `rizzdb-sqlbench` queries in instructions under callgrind (per run, with an
empty plan's count subtracted) for both builds and applies the threshold to those, so the
process rule "confirm a flagged sub-millisecond query by instruction counts" is one command.
