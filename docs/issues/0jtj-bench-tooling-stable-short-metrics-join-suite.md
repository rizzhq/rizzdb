---
id: ISS-0jtj
title: "Bench tooling: stable short metrics, join suite, host profiler, safer startup"
status: done
priority: P2
depends: []
created: 2026-12-17
closed: 2026-12-17
---

# ISS-0jtj — Bench tooling: stable short metrics, join suite, host profiler, safer startup

## Goal

Benchmark gates on sub-millisecond metrics could not settle a 10% bar:

- engine-ab's own old-versus-old half moved `pure_bitmap_facets` by 23%, `fts_update_docs` by
  up to 37% and the DML metrics by 16%. `fts_update_docs` times only 50 updates (about 1.5 ms)
  right after the OLTP suite.
- The profile suite ran `oltp/2d` at a different scale from the gate.
- The bench host has no profiler, and callgrind on devboxes is undocumented.
- Under valgrind, facets fall back to scans because background maintenance lags.

Also missing:

- No suite joins tables.
- DML regressions surfaced only on the bench host: no local A/B step exists.
- `gce_startup.py` runs real VM setup (`mkfs`, instance delete) outside a VM without a dry-run
  flag.
- Suite fixtures have no recorder.
- The gateway's `partial` status (final) is undocumented.
- The daily launch limit (12, raised to 16) blocked a closing run.

When this closes, every engine-ab metric has a noise floor below 10% or is judged against its A/A
half, a join suite and a profiler path exist, and the startup script refuses to run outside a VM.

## Outcome

- **Metrics judged against their A/A half.** `scripts/bench-smoke.py --save-comparison` writes
  each metric's delta; `--noise` reads an A/A run's deltas and fails a metric only past the
  threshold plus its own A/A delta, marking one whose A/A delta exceeds the threshold `NOISY`.
  The `engine-ab` suite saves its A/A deltas and passes them to its A/B run.
- **`fts_update_docs`** times 1,000 updates instead of 50 (the dedicated host run measured 3.8%
  between engines at 1,000 against 9.3% at 50).
- **False plan changes.** `EXPLAIN ANALYZE` output puts `Rows: N` straight after the plan, with
  no blank line, so the compared plan of `explain_json_attr_filter` held its timings and every
  comparison, A/A included, failed with `PLAN CHANGED`. The plan now ends at that line.
- **Joins.** The `items` SQL suite has `sql_join_pk_lookup` (about 200 index-selected rows
  joined on the primary key) and `sql_join_group` (a join under a grouped aggregate), with
  `explain_*` plans. Their rows match a Python computation over the same data. Their EXPLAIN
  showed wrong aggregate labels over a join: filed as ISS-8dq7.
- **Profiler path.** Suite `engine-profile`: the profiling build runs `bench-smoke.py` once at
  the gate's scale under `perf record` (children followed), with reports sorted by command,
  library and symbol. `docs/development-process.md` gives the callgrind recipe for devboxes
  (`--toggle-collect`, and the scan fallback when maintenance lags under valgrind).
- **Local DML A/B.** The measurement rules say to run `bench-smoke.py --suites sql` A/B locally
  for a write-path change before the bench host.
- **VM guard.** `gce_startup.py` refuses to run outside a Compute Engine VM (DMI product name)
  unless `RIZZDB_SUITE_DRY` is set.
- **Fixture recorder.** `python3 scripts/tests/gce_startup_suites_test.py record SUITE`
  rewrites a suite's fixture cases; re-recording unchanged suites reproduces the file byte for
  byte, and it recorded `engine-ab` and `engine-profile` here.
- **Docs.** `docs/bench-gcp.md`: `partial` is final, the limit is 16 launches a day, the engine
  suites and the recorder.

Checks: bench-smoke, gce startup and shim tests; a local quick A/A and A/B with `--noise`
(no false plan change); `check-scripts` ok (shellcheck not run); pre-push 13/13. Not run on the
bench host: `engine-ab` and `engine-profile` were checked by dry runs and the fixture replay
only.
