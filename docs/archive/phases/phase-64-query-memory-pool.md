# Phase 64 — Query Memory Pool (ISS-0037)

- **Status:** Done (2026-12-02)
- **Roadmap item:** ISS-0037
- **Goal:** Only a hash join's build side counted against a budget; everything else a query
  kept (a sort's input, its collected output, aggregate groups, materialized join results, the
  SQL playground's whole result) grew the process. On Cloud Run's 512 MiB the demo was killed by a
  few heavy queries at once, so it ran with 1 GiB and admitted one analytics or SQL query at a
  time (`HeavyGate`, 2026-12-02).

## Behavior

- `QueryMemoryPool` (`rizzdb-query`, `budget.rs`): a byte limit shared by concurrent queries.
  `pool.run(f)` meters one query on the calling thread; a nested run keeps the outer meter.
- **Charges** (an estimate of the bytes kept, reserved via atomic CAS so an oversized charge is
  refused without pushing `pool.used` past the limit or poisoning concurrent queries, and returned
  when the query ends): a scan batch held whole (row ranges, ordered-index and bitmap reads), a
  sort's input batches (`SortOp` and `sort_result_set`), the output batches a query collects, each
  new aggregate group (160 bytes), a materialized join result and the row form of a row-based
  join's inputs, a streamed join's build side, CTE materialization, `exec_scan_with_exprs`,
  `DISTINCT`/`OFFSET`, facet candidates and `facet_rows`' selected rows. Text, JSON and bytes
  values count their length plus 48 bytes.
- **Checks** at batch boundaries: once a charge would take the pool past its limit, the query
  fails with `MemoryBudgetExceeded { used, budget }`. When the query ends, however it ends, its
  charges return to the pool. Streaming work (a scan folded into an aggregate, a streamed join's
  probe side) holds one batch and is not charged.
- `DatabaseConfig::query_memory_limit` (facade): the pool shared by [`Database`], [`Connection`],
  [`PreparedStatement`], and `server::Server` queries (zero-cost `None` branch when unset).
  `Database::query_memory_pool` exposes it.

**Demo:** `query_memory_limit` = 128 MiB; past it the request answers 503 ("narrow it or try
again"); the playground converts only the 200 rows it shows. `HeavyGate` is removed. The image
tunes glibc malloc (`MALLOC_ARENA_MAX=2`, `MALLOC_MMAP_THRESHOLD_=131072`,
`MALLOC_TRIM_THRESHOLD_=1048576`), and Cloud Run runs with 512 MiB again.

## Tests

- `budget::tests::charges_fail_past_the_limit_and_return_at_the_end`.
- `facade_and_server::read_queries_fail_past_the_query_memory_limit`: a sort of every row, a whole
  result and a group per row each fail under 2 MiB and free their share; a streamed aggregate
  and a top-5 succeed.

## Outcome (1,000,000 products, `--release`, local; RSS)

A burst of 26 concurrent requests (4 analytics, 4 "Category Price Stats", 2 "Laptops by CPU",
2 each of `SELECT *`, `ORDER BY name`, `GROUP BY name` and a 1M-row join, 4 searches, 4 listings),
four times after a warm-up:

| | Before (gate removed, no pool) | Pool + default malloc | Pool + tuned malloc |
| --- | --- | --- | --- |
| Peak RSS | — (one heavy query took +176 MiB) | 630 → 849 MiB | **398–472 MiB** |
| RSS after the bursts | — | 818 MiB | **389 MiB** |

Over-limit requests answer 503; storefront requests mostly succeed during a burst (a search can
be refused while 20 heavy queries hold the pool). Not addressed: a refused query is not queued
(it fails at once); a charge is checked after the batch is built, so a query can overshoot by
one batch.

## Amendment (2026-12-02)

The first 256 KiB a query charges are free (`FREE_BYTES`, not counted in the pool): since the
pool also meters `Connection`, prepared statements and the server, a point read or a checkout's
statements must not fail because heavy queries hold the whole pool. The pool's slack is 256 KiB
times the concurrent queries.
