---
id: ISS-0104
title: "A columnar scan reads, sizes, zeroes and checks every chunk again on each scan"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0094
created: 2026-12-05
---

# ISS-0104 — A columnar scan reads, sizes, zeroes and checks every chunk again on each scan

## Goal

- A scan of a column-primary table of 1M rows over three integer columns makes about 600
  `pread` and 600 `statx` calls (one of each per chunk), fills each read buffer with zeros
  before the read, and runs CRC-32C over every chunk, on every scan: the chunks are not kept
  between scans (peak RSS 17 MiB). In the profile of `SELECT SUM(a), SUM(b), MAX(c)` after
  ISS-0094 these are about 12 instructions a row for the CRC, 12 for the zeroing and 8 for
  the copy, of about 110 in all, plus the system calls a profile of instructions does not show;
  DuckDB answers from its buffer pool in 3.6 ms (one thread) against 13 ms.
- When closed: a chunk read by a scan is found again by the next scan without a read, a size
  lookup or a second check (the block cache, under its memory bound), the buffer of a read
  is not zeroed first, and the issue records the figure before and after on the engine
  comparison's scan statements. The per-slice lists of a bulk slice (`puts`, `positions`,
  the row ids) are part of the same per-row cost: built only when read.
