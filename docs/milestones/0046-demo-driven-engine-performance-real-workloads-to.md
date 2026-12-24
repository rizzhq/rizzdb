---
id: MS-0046
title: "Demo-driven engine performance: real workloads to synthetic benchmarks"
status: planned
created: 2026-12-24
---

# MS-0046 — Demo-driven engine performance: real workloads to synthetic benchmarks

## Goal

Systematically capture, profile, and eliminate real multi-second engine bottlenecks observed in
realistic 1M–10M-row e-shop workloads (storefront multi-facet filtering, JSON `specs` facets,
mixed-direction `ORDER BY ... LIMIT`, HTAP dashboard `JOIN` + `GROUP BY`, and multi-million-row
bulk seeding + index build), turning every bottleneck into a deterministic synthetic benchmark in
`rizzdb-bench` and optimizing the general-purpose engine (never special-casing demo schemas or
queries).

## Guardrails (Non-Negotiable)

- **Zero compromise on correctness:** Every optimization must preserve exact MVCC snapshot
  isolation, SQL semantics (`NULL`, types, tie-breaking, error codes), cancellation, and resource
  bounds, verified by differential/oracle and spill tests.
- **One unified path over special-case fast paths:** Always prefer strengthening one clean,
  general-purpose planner/operator/index execution path rather than adding narrow special-case
  branches for specific query shapes, schemas, or demo patterns.

## High-Level Design

1. **Real-workload capture & profiling (local / dedicated bench host — never production demo):**
   Exercise every user-facing flow of the 1M-product `demo-shop` over `pgwire` (`/` facets,
   category JSON facets, sorting, typeahead/FTS search, product detail + reviews, cart/checkout,
   `/admin` dashboard, `/orders`, `/customers`) and capture `EXPLAIN ANALYZE`, wall time, memory
   usage, and I/O counters for every slow SQL statement.
2. **Reference-first baselines:**
   Run the same slow queries and datasets against PostgreSQL 19 (and DuckDB where analytical) first
   to establish physical baselines and separate planner/algorithmic gaps from hardware limits.
3. **Deterministic synthetic benchmarks (`rizzdb-bench`):**
   Distill each bottleneck into a clean, schema-independent synthetic benchmark so every engine
   change has an exact, reproducible `before → after` measurement.
4. **General-purpose engine optimizations (seeded by known candidates):**
   - Bounded Top-N heap sort (`O(LIMIT + OFFSET)`) and proactive `RunSorter` spill headroom under
     tight shared `query_memory_limit` (`ISS-8kbr`).
   - Fast single-pass multi-index backfill and parallel `FULLTEXT` / `BITMAP` / `ORDERED` index
     build targeting 10M-product seeding (`ISS-xsxs`).
   - Additional planner, scan, facet-aggregation, JSON extraction, and join optimizations surfaced
     by step 1 profiling.
5. **Re-verify end-to-end:**
   Re-run the full synthetic suite and 1M+ e-shop workload, recording exact `before → after`
   speedups and confirming zero regressions in correctness, resource bounds, and CI.

*(Full issue breakdown, exit criteria, and measurement protocol will be finalized when `MS-0046` is
activated.)*
