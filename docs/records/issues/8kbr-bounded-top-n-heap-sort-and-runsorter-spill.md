---
id: IS-8kbr
title: "Bounded Top-N heap sort and RunSorter spill headroom under tight query_memory_limit"
status: done
priority: P1
milestone: MS-0046
depends: [IS-2wp7]
created: 2026-12-24
closed: 2026-12-24
---

# IS-8kbr — Bounded Top-N heap sort and RunSorter spill headroom under tight query_memory_limit

## Goal

On a 1,000,000-row `products` table running under `--query-memory-limit-mb 256`, a query with
mixed-direction `ORDER BY price_cents DESC, id ASC LIMIT 24` (which cannot use the
`(price_cents, id)` ordered index) failed with `53200: memory budget exceeded: 259005615 bytes >
268435456 bytes` instead of completing within the memory budget.

Three root causes combine:

1. **Missing Top-N bounded heap in `Sorted::new` (`crates/rizzdb-exec/src/select.rs`):**
   `SelectPlan::run` computes `keep = limit.map(|n| n.saturating_add(offset))` but does not pass
   `keep` to `Sorted::new`. As a result, `ORDER BY ... LIMIT 24` pushes all 1,000,000 rows into
   `RunSorter` and only applies `LIMIT 24` afterward in `Emit`, instead of maintaining a bounded
   `O(limit + offset)` max-heap in ~10 KiB of RAM (as PostgreSQL's `tuplesort_set_bound` in
   `refs/postgres/src/backend/utils/sort/tuplesort.c` and DuckDB's `TopNHeap` in
   `refs/duckdb/src/common/sort/topn_heap.cpp` do).
2. **Mixed-direction `ORDER BY` disqualifies ordered-index prefix stop (`crates/rizzdb-exec/src/access.rs`):**
   `key_order` returns `None` when key 1 reverses direction relative to key 0 instead of returning
   the matched prefix with tie-extension, forcing a full scan instead of stopping after `keep`
   rows plus the boundary tie group.
3. **`RunSorter` spill headroom under a shared index + query memory pool:**
   When resident secondary indexes and/or concurrent queries already occupy a large fraction of the
   shared `--query-memory-limit-mb` budget, `RunSorter` should spill smaller runs to disk early
   rather than failing with `53200` on `ensure_headroom` / next-batch reservation whenever disk
   spill (`create_spill_file()`) is available.

## Scope

- Implement bounded Top-N heap execution (`O(limit + offset)` memory, with root boundary rejection)
  in `Sorted::new` when `keep` is finite and fits within the query budget, falling back cleanly to
  `RunSorter` for unbounded sorts or large `OFFSET + LIMIT`.
- Fix `key_order` to preserve the matched ordered-index prefix with tie-extension on mixed-direction
  `ORDER BY ... LIMIT` queries.
- Ensure `RunSorter` proactively flushes/spills its in-memory run whenever remaining shared
  budget headroom is tight, so unbounded `ORDER BY` over 1M+ rows completes on disk instead of
  returning `53200` when spill storage is available.
- Add regression, differential, spill-oracle, and `pgwire` tests verifying `ORDER BY ... DESC, id
  ASC LIMIT 24` and unbounded sorts under tight `query_memory_limit`.

## Outcome

Delivered as specified (verified via local `scripts/check-closeout.py --pre-push`, new unit/spill
and `pgwire` tests, and release `catalog_bench.py` verification under `--memory-mb 32`):

- **Bounded Top-N heap (`crates/rizzdb-exec/src/spill.rs`, `crates/rizzdb-exec/src/select.rs`):**
  Added `RunSorter::new_bounded` with a deterministic binary max-heap (`O(limit + offset)` RAM,
  `seq`-stable tie-breaking) and zero-allocation key-only root rejection in `RunSorter::push_batch`,
  wired from `SelectPlan::run` and `SelectPlan::run_limited`. Large Top-N bounds exceeding memory
  budget seamlessly spill to disk and cap `KWayMerge` output to `bound`.
- **Mixed-direction ordered-index prefix stop (`crates/rizzdb-exec/src/access.rs`):** Fixed
  `key_order` to `break` rather than `return None` when a trailing sort key reverses direction or
  differs in nullability, preserving the matched prefix with tie-extension (`IndexKeep` / `Stop`).
- **Shared memory-pool spill headroom (`crates/rizzdb-core/src/memory.rs`,
  `crates/rizzdb-query/src/budget.rs`, `crates/rizzdb-exec/src/select.rs`):** Capped
  `MemoryManager::remaining` by global `total_budget - total_used()`, consulted `MemoryManager` in
  `QueryMemoryPool::remaining_bytes` whenever either class share or `total_budget` is bounded, and
  dropped the current batch before `ensure_headroom` with generous multi-batch headroom so
  unbounded sorts spill cleanly instead of failing with `53200`.
- **Verification:** Added `top_n_mixed_direction_prefix_stop_and_shared_memory_manager_spill`
  (`crates/rizzdb-query/tests/fast/sql/spill.rs`) and
  `pgwire_mixed_direction_top_n_and_spilled_sort_under_tight_budget`
  (`crates/rizzdb-server/tests/suite/pgwire_basic.rs`). Local release 10k `catalog` check under
  `--memory-mb 32`: `topn_mixed_dir` `19.49 ms -> 0.20 ms` (`97x`), `topn_filtered_mixed`
  `4.11 ms -> 0.30 ms` (`13.7x`), identical SHA-256 digests (`860a030d`, `703cf81f`). Decision-grade
  1M GCE numbers will be measured in `ms46-close`.

