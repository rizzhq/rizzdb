---
id: ISS-0058
title: "A column scan reads a group's chunks together"
status: done
closed: 2026-12-04
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0052
created: 2026-12-04
---

# ISS-0058 — A column scan reads a group's chunks together

## Goal

- E2 (the first request of a fresh instance ≤ 300 ms) is missed by the requests that scan the
  products' columns: "Category price stats" 626 ms first against 98 ms warm (6,603 file reads
  of ~430 bytes), "Laptops by CPU/RAM" 385 against 63, the wide range 343, the sorted search
  302. On the deployed image a file read costs about the same whatever its size below a few
  KiB, and a column scan reads each chunk of a group on its own.
- General case: a cold column scan of several columns (or of one column with its sequences,
  timestamps and kinds) on a disk whose reads are latency-bound.

## Behavior

- At a group's load, a column scan reads the group's chunks it may read (sequences unless
  dense, timestamps unless one, kinds unless clean, each output slot the group holds) that the
  cache does not hold in one file read of the span from the first to the last of them, when
  there are two or more and the span is at most 64 KiB (the point path's `COALESCE_SPAN`) and
  at most four times their bytes plus 4 KiB; each chunk is cut out, structurally checked and
  held as before, and the span dropped (`RunHandle::scan_chunks`). Otherwise as before, a
  read per chunk when first needed.
- A chunk read this way is checked even if the scan's filter leaves none of its rows (a
  corrupt chunk of such a group is now an error where it was not read before).
- The cache is still only peeked (Phase 15 decision 8).

## Tests

- `column_scan::a_group_s_chunks_are_read_together`: three columns of a compacted table, with
  and without a filter: the reference's rows, and at most one read of a loaded group's chunks
  beside one other read per group (52 reads for 39 chunks without the change; it fails
  then).
- The scan's memory bounds (`scan_memory_is_bounded_*`: the span is not held) and the
  fast tier, also with tiny LSM settings.

## Outcome

Delivered as specified. Locally (the 1M image): "Category price stats" 6,603 → 3,750 file
reads (2.8 → 4.5 MB); "Laptops by CPU/RAM" 3,300 reads, one a group. The deployed first-request
figures come with the next measure of MS-0006 (E2).
