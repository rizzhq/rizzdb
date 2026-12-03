---
id: ISS-0037
title: "Query memory pool: what read queries keep, shared limit, demo back on 512 MiB"
status: done
depends: [ISS-0034]
---

# ISS-0037 — Query memory pool: what read queries keep, shared limit, demo back on 512 MiB

## Outcome

Read queries charge what they keep (scan batches held whole, sort input, output, aggregate
groups, join results) to a pool shared by concurrent queries
(`DatabaseConfig::query_memory_limit`); past it a query fails instead of growing the process.
The demo drops its one-heavy-query gate and runs on 512 MiB again (26 concurrent heavy queries
peak at ~470 MiB with tuned malloc).

## Specs

Phases [64](../archive/phases/phase-64-query-memory-pool.md)
