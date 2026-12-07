---
id: ADR-0045
title: "Binaries stay on the system allocator"
status: accepted
created: 2026-12-06
issues: [ISS-0118]
---

# ADR-0045 — Binaries stay on the system allocator

## Context

Profiling in ISS-0114 showed that queries building very large transient aggregation states
(630k+ groups, ~100 MiB) spend ~25 % of their wall time faulting pages from the OS when glibc
returns freed mmap arenas after each query. Testing `mimalloc` as the global allocator in
`rizzdb-sqlbench` (ISS-0118) reduced 630k-group latency by ~25 % and 100k-join latency by
~15 %, with no change on small-state queries, at the cost of keeping **45–60 MiB** more
resident memory (and adding a C build dependency).

Meanwhile, compact single-cache-line `SparseGroups` and wide-jump `Kernel::fold` pre-checks
(ISS-0119) already brought `group by 100k integers, top 10` on GCP from 42.99 to 21.02 ms
(ahead of DuckDB's 21.29 ms) on glibc, while peak RSS across all four comparison classes
remains **133–135 MiB** (3.9x lower than DuckDB's 523 MiB).

## Decision

The workspace binaries (`rizzdb-demo-shop`, `rizzdb-sqlbench`, `rizzdb-experiment`) stay on
the system allocator (no global `mimalloc` or `jemalloc` override). The engine remains a
pure-Rust library that respects whatever allocator the embedding binary chooses.

## Alternatives considered

- **Global `mimalloc` in binaries:** ~15–25 % faster on repeated 100 MiB+ transient states,
  but adds a C dependency and retains 45–60 MiB of RSS (significant on 512 MiB Cloud Run
  instances), without a clear enough win across typical workloads.
- **Global `jemalloc` (`tikv-jemallocator`):** measured slower than or equal to glibc on
  100k/630k grouping in ISS-0118.

## Consequences

- Peak memory stays minimal (133–135 MiB on the 1M-row engine comparison) and builds remain
  free of an allocator C dependency.
- Embedders running repeated large-state analytical queries on ample RAM remain free to set
  a custom `#[global_allocator]` in their own binary.
- Revisit only if a future memory-intensive workload (such as multi-core partitioned
  aggregation in MS-0010 / ISS-0016) demonstrates a large end-to-end gain that justifies the
  RSS trade-off.
