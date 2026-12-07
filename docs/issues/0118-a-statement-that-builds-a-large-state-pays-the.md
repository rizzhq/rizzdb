---
id: ISS-0118
title: "A statement that builds a large state pays the system for its memory again every time: the binaries' allocator"
status: done
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0114
created: 2026-12-05
closed: 2026-12-06
adrs: [ADR-0045]
---

# ISS-0118 — A statement that builds a large state pays the system for its memory again every time: the binaries' allocator

## Goal

- Found in ISS-0114's profile: a statement that builds a large state (the groups of an
  aggregation with 1M groups: about 100 MiB) spends a quarter of its time taking that
  memory from the system. The binaries use the system allocator (glibc), which returns
  large blocks to the system when the statement ends, so the next statement faults every
  page in again and copies each array as it grows.
- Measured 2026-12-05 in the session container (the comparison's 1M rows, column-primary,
  one thread, warm, the lower of two runs, ms; `rizzdb-sqlbench` with the allocator as its
  global one):

  | statement | glibc | glibc keeping its memory (`MALLOC_TRIM_THRESHOLD_`, `MALLOC_MMAP_THRESHOLD_`) | mimalloc 0.1 | jemalloc (tikv-jemallocator 0.6) |
  |---|---|---|---|---|
  | two integer keys into about 630k groups, first 10 | 165 to 176 | 129 | 118 to 125 | 171 |
  | one integer key into 100k groups, first 10 | 41.7 to 46.8 | 41.0 | 37.0 to 41.5 | 47.5 |
  | join to 100k rows | 30.3 to 32.5 | 32.8 | 25.5 to 26.8 | 28.5 |
  | the nine statements of small states (scans, filters, few groups) | – | no change | no change (−0 to −7 %) | no change (−0 to −6 %) |

  Peak resident memory of the process, glibc → mimalloc: the twelve statements 44.9 → 89.8
  MiB (row-primary 47.9 → 82.5); the 630k groups 121.6 → 181.5 MiB (119.1 → 169.5).
- The engine is a library: the allocator belongs to the binary that links it. The binaries
  here are `rizzdb-demo-shop` (the deployed demo), `rizzdb-sqlbench` and
  `rizzdb-experiment` (the measurements).
- **Waits for the user** (a resource bound: the process keeps 45 to 60 MiB more): whether
  the binaries take mimalloc (a new dependency that compiles C; one line a binary), with
  which settings (its purge delay bounds how long freed memory is kept), and whether the
  README recommends it to embedders. Until decided the comparison is measured with the
  system allocator, as SQLite is; DuckDB ships jemalloc.
- When closed: the decision is an ADR; if taken, the three binaries use the allocator, the
  comparison's figures and the peak memory before and after are recorded, and the demo's
  memory under its load is checked against its service's limit before the deploy.

## Outcome

- Decision recorded in **ADR-0045** (2026-12-06, confirmed by the user): keep the system
  allocator in all workspace binaries. With ISS-0119 already bringing `group by 100k integers,
  top 10` to 21.02 ms on glibc (ahead of DuckDB), the +45–60 MiB RSS cost and C dependency of
  `mimalloc` are not worth the marginal gain.
