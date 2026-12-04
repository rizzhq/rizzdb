---
id: ISS-0067
title: "A Cloud Run job measures first requests, the image's disk and a reference engine outside production"
status: in-progress
priority: P1
milestone: MS-0006
depends: []
created: 2026-12-04
---

# ISS-0067 — A Cloud Run job measures first requests, the image's disk and a reference engine outside production

## Goal

- The first-request measurements (MS-0006 E2) ran on the production demo: each reading a new
  revision of the public service. That disturbs the service, and it cannot hold an experiment
  (another engine, a disk probe) beside the engine under the same conditions.
- The remaining E2 cost is file reads of the image (~200 ms whether a request makes 826 reads
  or 210), unexplained. A reference engine on the same data and a probe of the image's disk
  say what a first request can cost there and what layout it rewards.
- When closed: a Cloud Run job of its own, in the bench project, measures on fresh instances
  (one per task) the engine's first requests, DuckDB's on the same products, and read patterns
  on the image's files; its first results are in this issue.

## Behavior

- `scripts/bench/cloudrun-job/`: `bench.py` (modes `rizz-*`, `duck-*`, `probe-*`; one JSON
  line per task), a `Dockerfile` over the demo's image (binary and `/data` unchanged, plus a
  DuckDB file exported from it at build), a Cloud Build config template.
- `scripts/bench/cloudrun_job.py`: `render` (the build config with inline sources, for the
  gcloud MCP tool), `summary` (a table from the job's log).
- `docs/bench-gcp.md` says how to build, run and read it.

## Tests

- `scripts/tests/cloudrun_job_test.py`: the rendered config (inline sources decode to the
  files), the summary's medians, the task-to-mode mapping, the scatter plan, the profile sum.
