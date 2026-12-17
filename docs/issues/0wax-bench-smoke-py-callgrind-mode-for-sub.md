---
id: ISS-0wax
title: "bench-smoke.py callgrind mode for sub-millisecond sqlbench queries"
status: done
priority: P2
depends: []
created: 2026-12-15
closed: 2026-12-17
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

## Outcome

`scripts/bench-smoke.py --callgrind [--queries NAME,...] --baseline-bin-dir B --bin-dir C`
measures the `items` suite's timed queries (`read.json` and `dml.json`) in instructions per run
for both builds and applies the threshold, `--noise` and the row digests to them.

- **Per run:** each query runs under callgrind once with its warmups alone and once with
  warmups and measured runs; the metric is the difference per run, so opening the database and
  the warmups cancel out. A write query runs each of its statements once, as in its suite.
- **Main thread only (`--separate-threads=yes`, file `-01`):** the statements run there; the
  background thread's work varied by up to ~150K instructions between identical processes, as
  much as six `sql_pk_point` runs.
- **Runs sized per query:** the main thread itself still varied by up to ~1M instructions between
  identical processes (`memcpy`/`malloc`), which put a fixed 32-run `sql_pk_in_50` at +7% A/A.
  A probe of 8 runs now estimates the cost per run, and a read query runs until its measured
  runs reach about 100M instructions (at most 20,000 runs, whole cycles of its statements).
- **A/A on this devbox (full suite, `--scale quick`):** every query within ±1.8%, in 4.5
  minutes; the same metrics agreed across separate invocations (`sql_join_group` 55.23M both).
- A saved baseline in the other unit is refused; unit tests cover the plans, the run sizing, the
  query selection and the summary parsing. `docs/development-process.md` names the command in
  its micro-latency rule. Not run on the bench host.
