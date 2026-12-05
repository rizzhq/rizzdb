---
id: ISS-0107
title: "A scan of a row-primary table checks, walks and caches every block it reads"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0102
created: 2026-12-05
---

# ISS-0107 — A scan of a row-primary table checks, walks and caches every block it reads

## Goal

- After ISS-0102 a full scan of a row-primary table of 1M rows and 16 columns takes about
  320 ms for `COUNT(*)` and 335 ms for the sum of a column (SQLite 30 ms): the time is no
  longer in the cursor but in loading 50 000 blocks of about 20 rows. A sampled profile:
  the block decode 51 % (CRC-32C 19 %, the walk of every value of every row 12 %, keys and
  arrays per entry the rest), the block cache's insert and the eviction it causes 22 %
  (the table is larger than the cache, so every scan replaces its content), the read 11 %
  (the kernel's copy; the read buffer's bytes are copied once more into each block).
- The class: any scan of a row-primary table larger than the block cache, and the point
  reads that share the cache with it.
- When closed, decided and measured, each on its own:
  - what a scan may insert into the block cache (with ISS-0047: a scan of a small table
    should find its blocks again; a scan of a large one should not evict the point reads'
    blocks nor pay an insert and an eviction per block);
  - whether a scan's blocks are decoded from the read buffer without a copy and without an
    array per entry (a block view over the span);
  - the walk of every row at the block's decode (a framing check before any value is read;
    giving it up to the scan's own decode is an integrity decision: an amendment of the
    ADR that set the lazy decode);
  - larger blocks or a row format whose columns are found without passing the ones before
    (ADR-0015), if the above leave the gap to SQLite above five times.

## Notes

- 2026-12-05, ISS-0047: the first item is decided and done: a scan leaves its blocks in the
  cache only when the table's entry runs take at most a quarter of its capacity. The
  1M-row scan fell from about 305 ms to about 190 ms (`COUNT(*)`), the process's peak memory
  from 190 MB to 49 MB. The other items stand.
- 2026-12-05, ISS-0120: the blocks' sum is computed by carry-less multiplication: the
  1M-row scan (`SUM(amount)`) 217 → 178 ms. The profile now: the read 17 %, the block
  decode 26 %, the walk of every row 12 to 18 % (a build without it and without the sum:
  134 ms; giving it up stays an integrity decision of the user), the decode mode 10 %.
