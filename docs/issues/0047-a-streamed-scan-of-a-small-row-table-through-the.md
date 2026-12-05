---
id: ISS-0047
title: "A streamed scan of a small row table through the block cache"
status: done
closed: 2026-12-05
priority: P1
milestone: MS-0008
depends: [ISS-0052]
split-from: ISS-0044
created: 2026-12-03
---

# ISS-0047 — A streamed scan of a small row table through the block cache

## Goal

- A streamed scan of a row table (`Txn::rows_columns`) does not fill the block cache and
  re-reads and re-decodes its blocks every time: the demo's `order_items` (125k rows) takes
  ~75 ms streamed against ~26 ms collected through the cache; the analytics request's scans
  are now most of its time. Decide what a streamed scan of a small table may cache.
- General case: repeated streamed scans of a table small against the cache, in any workload.

## Behavior

- Since ISS-0102 a scan of a row-primary table reads its blocks in spans and inserted each
  into the block cache, so a small table's next scan found them (the case of the goal). The
  open half was a table larger than the cache: every scan replaced the cache's content, a
  block at a time.
- The rule: a scan leaves the blocks it reads in the block cache only when the data blocks
  of all the table's entry runs take at most a quarter of the cache's capacity
  (`SCAN_CACHE_SHARE`; decoded blocks are charged about twice their stored bytes, and the
  cache serves other tables and the point reads). Decided once per scan.
- A scan of a larger table still uses the blocks it finds in the cache and inserts none; a
  point read inserts its block as before. Results do not change.

## Tests

- `a_scan_fills_the_cache_only_with_runs_small_against_it` (the run level: at the share
  and just past it, by the cache's size and by the other runs' bytes; a point read after
  the scan hits or inserts).
- The scans' results: the existing differentials on both cache sizes (the default and
  `RIZZDB_LSM_TINY`).

## Outcome

Delivered as specified, with ISS-0107's first item (what a scan may insert).

**Measurements** (the session, 2026-12-05, noisy; the comparison's row-primary database,
1M-row `facts` in about 45 runs of 8.7 MB, the default cache; `rizzdb-sqlbench`, before and
after interleaved twice, minimum / median, ms):

| statement | before | after |
|---|---|---|
| `COUNT(*)` of `facts` (larger than a quarter of the cache) | 285–307 / 303–309 | 183–200 / 187–208 |
| sum of one column of `facts` | 329–332 / 331–349 | 222–223 / 232–235 |
| `GROUP BY` 10 integers of `facts` | 350–370 / 401–439 | 238–266 / 240–280 |
| `COUNT(*)`, `SUM(id)` of `big_dims` (100k rows, kept) | 5.4–7.6 / 5.5–7.8 | 5.4–5.5 / 5.5–5.9 |
| 2000 point reads of `facts` after the scans | 5.6–6.0 / 6.0–7.2 | 4.6–5.6 / 4.9–6.3 |

The process's peak memory over the scan statements fell from 190 MB to 49 MB (the cache no
longer fills with the scanned table).

**Gates:** the pre-push checks (fmt, clippy with all targets and with `--lib --bins`, `check-disallowed`, `records.py check`, nextest `ci` 1406 tests); the full checks: nextest of the workspace 1619 passed, doc tests, the differentials in release 126 passed, clippy in release, rustdoc with all features, `RIZZDB_STORAGE=column` 1619 passed, `RIZZDB_LSM_TINY=1` 1618 passed and the one known failure (`compact_table_rewrites_flushed_runs_into_larger_row_groups`, ISS-0080). Not run: loom, `check-bench-plain.py`, the per-crate `cargo check`, rustdoc without features, shellcheck.

**Follow-up:** the rest of ISS-0107 (the checksum, the walk and the copy per block).
