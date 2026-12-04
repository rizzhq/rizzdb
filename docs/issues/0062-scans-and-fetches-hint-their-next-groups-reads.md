---
id: ISS-0062
title: "Scans and fetches hint their next groups' reads to the file system"
status: done
closed: 2026-12-04
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0052
created: 2026-12-04
---

# ISS-0062 — Scans and fetches hint their next groups' reads to the file system

## Goal

- E2 (the first request of a fresh instance ≤ 300 ms) is missed on 3d2764f by "Category price
  stats" (356 ms; `file_read` 302 ms for 826 reads, ~370 µs each), "Laptops by CPU/RAM" (339;
  241 ms for 414 reads), search by price descending (358; 287 ms for 679) and search page 3
  (347; 376 ms for 435). The deployed image's random reads cost ~0.4–0.9 ms each and are
  issued one at a time: a column scan reads a group, decodes it, then reads the next; a fetch
  gathers one group after another. With the flushes' small groups (99951e9) the kernel's
  readahead served most reads (~60 µs average); with deep groups ~170 KB apart it does not.
- General case: any scan or multi-row fetch over run files on a disk whose reads are
  latency-bound (network or virtual disks, a cold page cache).
- When closed: a column scan and a column fetch hint the chunks of the next groups they will
  read to the file system (`posix_fadvise(WILLNEED)`), so several reads are in flight.

## Behavior

- `VfsReadFile::will_need(offset, len)`: a hint, default nothing; the standard VFS calls
  `posix_fadvise(WILLNEED)` (rustix, safe). It changes nothing a read returns.
- `RunHandle::will_need(g, chunks)`: hints the uncached, non-empty chunks of group `g`
  (counter `file_hints`).
- The column scan, at each group load, hints the chunks it will read of the next 8 groups of
  that source (across its runs), each group once, not those its filter's zones exclude.
- The column gather of a fetch (`multi_point_read_columns`) hints the touched groups' chunks 8
  groups ahead of the one it gathers.

## Tests

- `column_scan::a_scan_hints_the_chunks_of_its_next_groups`: equal rows to the reference;
  without a filter 36 hints for 39 chunks read (never more hints than chunks read); with a
  filter whose zones skip the later groups no hint for them (mutation-checked: hinting
  excluded groups gives 33 hints for 12 chunks read).
- `column_scan::a_fetch_hints_the_groups_of_its_next_rows`: a fetch of every fifth row equals
  the scan's values, with hints, at most one per file read.

## Outcome

Delivered as specified; `posix_fadvise(WILLNEED)` through `rustix` (new dependency, noted in
its commit). Deployed E2 (medians of 3, engine ms; file reads of one reading): before (3d2764f,
compacted image) stats preset 356 (826 reads, `file_read` 302 ms), Laptops 339, search price
descending 358, search page 3 347; with the hints (bc3af7e) 315 (`file_read` 160-237 ms), 362,
379, 252. The hints are issued (the stats preset 1,233) but the deployed disk reads them ahead
only partly; ISS-0063 serves them with reads of the demo's own.
