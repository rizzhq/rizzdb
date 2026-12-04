---
id: ISS-0067
title: "A Cloud Run job measures first requests, the image's disk and a reference engine outside production"
status: done
closed: 2026-12-04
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
- The bench gateway launches it (`POST /jobs`, `GET /jobs/<run>`; `cloudrun_job.py launch`,
  `results`), so a session measures with no GCP call to approve.
- `docs/bench-gcp.md` says how to build, run and read it.

## Tests

- `scripts/tests/cloudrun_job_test.py`: the rendered config (inline sources decode to the
  files), the summary's medians, the task-to-mode mapping, the scatter plan, the profile sum.
- `scripts/tests/gateway_test.py`: the job's build request, the launch's checks and limits.

## Outcome

Delivered as specified, plus the launch through the gateway (asked for by the user during the
work, so that a measurement needs no approval). The gateway's own deploy now reads its sources
from GitHub by commit: an inline archive typed into the gcloud MCP tool arrived corrupted.

First results: run `e2-e0e49e5-1` (job execution `rizzdb-bench-job-tqcxs`), demo image
e0e49e5, 30 tasks, each a fresh instance (1 vCPU, 512 MiB, gen2, `europe-west1`), three
readings per mode; 29 result lines (one `duck-stats` line is missing from the log; a fourth
reading from the earlier hand-run execution `g967k` is given in brackets). Engine ms.

| Mode | First request (readings) | Median | Warm |
| --- | --- | --- | --- |
| RizzDB stats | 402, 421, 451 | 421 | 64 |
| RizzDB laptops | 412, 417, 481 | 417 | 83 |
| RizzDB search, price desc | 339, 400, 423 | 400 | |
| RizzDB point | 2.2, 3.0, 6.7 | 3.0 | 0.1 |
| DuckDB stats | 242, 265 (142) | 242 | 19 |
| DuckDB laptops | 159, 275, 333 | 275 | 15 |
| DuckDB point | 33, 180, 190 | 180 | 2.5 |

| Disk probe on the image's run files (438 MB, 112 files) | First touch |
| --- | --- |
| 800 reads of 4 KiB scattered over 107 files | 3.4 to 3.9 s (p50 0.1 to 0.2 ms, max 25 to 31 ms); again: 3 to 7 ms |
| the same 800 reads next to each other in one file | 32 to 41 ms |
| one read of those bytes | 17 to 32 ms |
| 64 MiB sequential from 8 files | 390 to 565 ms (115 to 165 MB/s) |

What the figures say:

- The image's disk loads lazily, in regions, at about 115 to 165 MB/s with about 15 to 30 ms
  for a first touch. A read of bytes whose region is loaded costs microseconds. The cost of a
  first request is therefore the number of distinct regions it touches, not its reads or
  bytes: 800 scattered small reads cost as much as reading every run file whole (3.5 s);
  the same reads side by side cost one or two touches (35 ms).
- The engine's first requests read little (stats: 1.9 MB in 826 reads; laptops: 5 MB in 414)
  but from places spread over the table's runs, where a row group holds every column: its
  `file_read` phase is 310 to 350 ms of the 400 to 480.
- DuckDB, whose file holds each column's blocks together (16 to 26 reads for these queries),
  is faster but not fast here: 160 to 330 ms on a first request against 9 to 20 ms warm. On
  this disk the reference engine is at the edge of MS-0006 E2 (300 ms) too.
- A layout that keeps one column's chunks of a run next to each other would put a scan's
  bytes in a few regions: by the probe, tens of ms where the engine now spends over 300.
  Filed as ISS-0068.
- The job's readings of the engine are about 100 ms above the production measurement's for
  the same build (stats 292, laptops 335, search 293 there). Not explained: the job asks at
  once after the server is ready and its image has one more layer; the comparison within the
  job (engine, DuckDB and probes under the same conditions) is what it is for.

Local comparison before the job (the session's container, cold page cache, one thread, 1M
products): DuckDB first 23 to 36 ms and warm 8 to 10 ms on stats and laptops against the
engine's 72 to 88 ms and 48 ms; DuckDB's file is 40 MB, the engine's tables without indexes
110 MB. The warm CPU gap (48 against 9 ms) is a finding of its own, within E4 today.

Gate: `scripts/check-scripts.py` (shellcheck not run).
