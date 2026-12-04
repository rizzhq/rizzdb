---
id: ISS-0046
title: "Demo cold start"
status: done
closed: 2026-12-04
priority: P1
milestone: MS-0006
depends: [ISS-0052]
split-from: ISS-0044
created: 2026-12-03
---

# ISS-0046 — Demo cold start

## Goal

- The database opens in 4–5 s, once in 40 starts in 16.6 s (cause unknown; not changed by
  Phases 67–69).
- General case: the open time of any database of this size (manifest, indexes, statistics),
  and its variance on a slow disk; not a shortcut for the demo's data.

## Behavior

Profile of the open of the demo's database (1M products, callgrind): 92 % of its instructions
were the load of the 15-position bitmap index (`LoadedIndexWriter::from_loaded`), which
inverts every bitmap into the per-row table of latest value codes with two map lookups and
a dirty-set lookup per row and position (15M rows × ~450 instructions).

- **The inversion by containers** (any bitmap index loaded from its file): the dirty rows of
  a value's bitmap are taken with one intersection, rule X9 (a clean row with bits for two
  values) is an intersection with the clean rows seen so far, and the latest values are
  filled page by page (`LatestValues::fill_sorted`). The same rows, codes, D and errors as
  before (X9 names the same row and values: the first value whose clean rows meet an
  earlier one's, at their smallest common row).
- **Narrow latest-value tables** (every bitmap index writer): a code is stored in 1, 2 or 4
  bytes, the narrowest that holds every code the table was given (each width keeps its own
  two sentinels); the first code past a width widens every page once. At 4 bytes a row per
  position these tables were 60 MiB of the demo's 150-200 MiB resident at start.
- **The fill by container** (second step, every bitmap index loaded from its file): a
  value's clean rows are written into the latest-value pages container by container: per
  page of rows one page lookup and one width dispatch, the container's own iteration inside
  (was: a per-row iterator, a slot list and a width match per row; 48 % of the open's
  instructions after the first step).
- **The demo's start counts no table** (its own code): on an already seeded database
  `seed_database` returns `None` instead of counting every table for the start-up line
  (`count_rows` counts on request); the counts scanned the row tables, 27 % of the open's
  instructions.
- **The demo reads its index files ahead** (its binary's own start-up, `prefetch`): from the
  process's start, four threads read the bitmap and full-text index files (the open reads
  them whole, 63 of its 85 MB) in 4 MiB ranges while the engine recovers its tables. A
  trial for the deployed image's file reads (latency-bound: ~0.3 s locally, 2.1 s median
  deployed, 16.7 s on a fresh host); locally on one CPU it costs ~50 ms.
- Not changed: the file format, what a writer does with the table, the open's other work.

## Tests

- `codes::tests::latest_values_keep_codes_and_sentinels_across_widenings`: set, cleared,
  unresolved and filled rows keep their codes through both widenings; `rows` counts them.
- `codes::tests::a_width_holds_its_codes_below_its_sentinels`: the bounds of each width.
- `codes::tests::fill_sets_its_rows_at_every_width`: the fill by container across page and
  container edges, a dense run and a far chunk, at each width (mutation-checked: a wrong
  page fails it).
- `prefetch::tests::ranges_cover_the_index_files_and_start_reads_them`: the index files whole,
  in ranges, largest first; no other file.
- `seed::tests::seed_small_and_reopen_idempotent`: a reopen does not seed, and the counts
  equal the seeded ones.
- The index file's load tests (`file_tests`: X9 and X10 at one and at several positions, D
  rows, the round trip) and the engine's reopen tests cover the inversion unchanged.

## Outcome

Delivered as specified (the inversion fills by container, the seed's table counts are not
recomputed at an open, the index files are read ahead in parallel). Local open of the 1M image
530 → ~290 ms; a pristine image opened cold on 1 CPU ~330 ms (~380 ms with the read-ahead
competing). Deployed (`deploy-demo.yml`, `measure`, E1 over every start of the run):

| build | starts | median | max | verdict |
| --- | --- | --- | --- | --- |
| 625f78e | 10 | 2.13 s | 16.7 s (the first start after the deploy) | missed |
| 6bdd48b | 10 | 1.98 s | 5.09 s | met |
| 99951e9 | 60 | 1.83 s | 3.41 s | met |

The 16.7 s start was the first on a host without the new image cached; it did not recur in the
two later runs. The milestone's final measurement repeats E1.

