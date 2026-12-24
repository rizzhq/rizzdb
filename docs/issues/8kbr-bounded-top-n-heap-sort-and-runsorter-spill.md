---
id: ISS-8kbr
title: "Bounded Top-N heap sort and RunSorter spill headroom under tight query_memory_limit"
status: planned
priority: P1
depends: []
created: 2026-12-24
---

# ISS-8kbr — Bounded Top-N heap sort and RunSorter spill headroom under tight query_memory_limit

## Goal

On a 1,000,000-row `products` table running under `--query-memory-limit-mb 256`, a query with
mixed-direction `ORDER BY price_cents DESC, id ASC LIMIT 24` (which cannot use the
`(price_cents, id)` ordered index) failed with `53200: memory budget exceeded: 259005615 bytes >
268435456 bytes` instead of completing within the memory budget.

Two root causes combine:

1. **Missing Top-N bounded heap in `Sorted::new` (`crates/rizzdb-exec/src/select.rs`):**
   `SelectPlan::run` computes `keep = limit.map(|n| n.saturating_add(offset))` but does not pass
   `keep` to `Sorted::new`. As a result, `ORDER BY ... LIMIT 24` pushes all 1,000,000 rows into
   `RunSorter` and only applies `LIMIT 24` afterward in `Emit`, instead of maintaining a bounded
   `O(limit + offset)` max-heap in ~10 KiB of RAM (as PostgreSQL's `tuplesort_set_bound` and
   DuckDB's `PhysicalTopN` do).
2. **`RunSorter` spill headroom under a shared index + query memory pool:**
   When resident secondary indexes and/or concurrent queries already occupy a large fraction of the
   shared `--query-memory-limit-mb` budget, `RunSorter` should spill smaller runs to disk early
   rather than failing with `53200` on `ensure_headroom` / next-batch reservation whenever disk
   spill (`create_spill_file()`) is available.

## Scope

- Implement bounded Top-N heap execution (`O(limit + offset)` memory) in `Sorted::new` when
  `keep` is finite and fits well within the query budget, falling back to `RunSorter` only for
  unbounded sorts or huge `OFFSET + LIMIT`.
- Ensure `RunSorter` proactively flushes/spills its in-memory run whenever remaining shared
  budget headroom is tight, so unbounded `ORDER BY` over 1M+ rows completes on disk instead of
  returning `53200` when spill storage is available.
- Add regression tests verifying `ORDER BY ... DESC, id ASC LIMIT 24` over large tables under a
  tight `query_memory_limit` (both Top-N heap path and spilled unbounded `RunSorter` path).
