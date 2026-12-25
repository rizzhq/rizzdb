---
id: MS-0048
title: "Standalone static Linux builds and global allocator evaluation"
status: planned
created: 2026-12-25
---

# MS-0048 — Standalone static Linux builds and global allocator evaluation

## Goal

Evaluate and deliver fully standalone static Linux release binaries (`x86_64-unknown-linux-musl`,
and optionally `aarch64-unknown-linux-musl`) for `rizzdb-server` and workspace CLIs/benchmarks,
paired with an empirically validated multithreaded global allocator (`mimalloc`, `jemalloc`, or
another production alternative) against the portable `glibc` baseline (`ADR-0045`):

- **Build on `MS-0047` telemetry:** leverage `CountingAlloc<A>` (`IS-knzh`),
  `rizzdb_memory_untracked_bytes`, and multi-client concurrency pressure tests from `MS-0047` to
  measure exact `live_bytes` vs. OS `RSS` (allocator retention and fragmentation) alongside
  throughput and tail latency on the GCE `c3-standard-4-lssd` benchmark host.
- **Evaluate global allocator candidates under static `musl`:** benchmark default `musl`
  `mallocng` (baseline) vs. `mimalloc` (including `MIMALLOC_PURGE_DELAY` / eager purge tuning)
  vs. `jemalloc` (and any strong Rust/C alternative) across analytical scans, high-cardinality
  `GROUP BY`, concurrent `pgwire` OLTP + analytics, and sustained memory-pressure workloads.
- **Standalone packaging and CI/CD:** verify `ring` + `musl` cross-compilation in GitHub Actions,
  `FROM scratch` container images for `rizzdb-server` and `rizzdb-demo-shop`, single-binary
  release artifacts running across Linux distributions (Debian, Ubuntu, RHEL, Alpine, NixOS) with
  zero `glibc` ABI coupling, and prebuilt CI → GCE bench VM delivery.
- **Record decision:** amend or supersede `ADR-0045` with verified numbers from the GCE benchmark
  host before switching default release artifacts.

Exit criteria, protocol, and reference-engine study (`## References`) are completed with the user
before activation.

## References

- At activation, study how 2–3 reference engines in `refs/` (`docs/project/references.md`, e.g.,
  ClickHouse, DuckDB, RocksDB, DataFusion/Limbo) configure static Linux builds, allocator choice,
  and memory purging back to the OS, and record verified `refs/<repo>/<path>` pointers here.
