---
id: ISS-0114
title: "GROUP BY over 100k to 1M groups is still 2 to 3 times DuckDB's time"
status: done
closed: 2026-12-05
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0084
created: 2026-12-05
---

# ISS-0114 — GROUP BY over 100k to 1M groups is still 2 to 3 times DuckDB's time

## Goal

- After ISS-0084 the engine comparison's many-group statements over 1M rows of a
  column-primary table take (one thread, warm, ms; DuckDB with `threads=1`): two integer
  keys into 1M groups 190 (DuckDB 64); a join with a text and an integer key into 100k
  groups, the first 10 by a sum, 93 (41); a text and an integer key into 10 000 groups 36
  (19); one integer key into 100k groups, the first 10, 48 (25). On a row-primary table the
  same statements take 380 to 460 ms, most of it the row scan (ISS-0107).
- Each row still costs a probe of the table of groups, a compare against the group's key in
  the key columns (a second cache miss with many groups) and an update of each aggregate's
  slot in a vector of its own (a miss an aggregate). References keep a group's hash, key
  and aggregate states in one row and update the states of a batch aggregate by aggregate.
- When closed: the statement with 1M groups is profiled (which of the probe, the key
  compare, the aggregate updates and the result's order is the time), the largest part is
  cut for every aggregation with many groups, or the issue records why not; figures before
  and after on the comparison's grouping statements and on few groups (no regression).

## Outcome

No engine change: the largest part is outside the engine, and the two cuts tried in it gave
nothing. Recorded here, with a follow-up for each part left.

Profile (2026-12-05, the session container; the statement with two integer keys, about
630k groups of 1M rows, 172 ms; 150 stack samples): `Aggregator::new_group` 41 % (of it a
quarter `realloc` copying the growing arrays, the rest mostly the first write to fresh
pages), `GroupTable::insert` 16 %, the key compare (`slots_same`) 16 %, the lookup loop
15 %, the result 13 %, the sums 6 %.

- The memory: with glibc told to keep its memory (`MALLOC_TRIM_THRESHOLD_`,
  `MALLOC_MMAP_THRESHOLD_`) the statement takes 129 ms instead of 176, with mimalloc as
  the binary's allocator 118 to 125, with jemalloc 171. The allocator is the binary's, and
  keeping memory raises the process's resident memory by 45 to 60 MiB: ISS-0118, which
  waits for the user.
- Tried and dropped: the likely group's keys read ahead of the compares of 64 rows
  (123 → 123 ms on mimalloc; the text and integer statements 74 → 83 and 29 → 35), a
  fourfold growth of a table above 65 536 slots (112 → 106 ms, within the noise).
- Left, with the memory aside: the key compare 20 %, the lookup 17 %, the table's growth
  15 %; their cut is another layout of the groups (ISS-0119, P3).

**Gates:** no code changed; `scripts/records.py check`.
