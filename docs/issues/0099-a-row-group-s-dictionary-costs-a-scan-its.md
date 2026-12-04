---
id: ISS-0099
title: "A row group's dictionary costs a scan its entries twice: the check and the build"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0090
created: 2026-12-04
---

# ISS-0099 — A row group's dictionary costs a scan its entries twice: the check and the build

## Goal

- A scan of a DICT Text slot pays per row group for every entry of its dictionary, whatever
  the rows read: the fused check at the chunk's end reads each entry about three times
  (`FusedCheck::finish` → `check_dict_full`: order, use, UTF-8), and the scan builds the
  entries again as strings for its batches of codes (`ValueChunk::text_dict`). Deep groups
  close at 512 KiB, about 5 000 rows of a table of 15 columns, so a slot of 1 000 distinct
  values has one entry per five rows.
- Measured (2026-12-04, the comparison's 1M rows, column-primary, the session, a profile
  by instruction counts of `GROUP BY tag`, 1 000 values): `slice_at` alone is 13 % of the
  statement, two thirds of it from the check and a fifth from the build; with their UTF-8
  validation, comparisons and allocations the dictionary entries are about a third of
  57 ms, against DuckDB's 6.7 ms for the statement.
- The class: scans of text columns with many distinct values per group (hundreds or more),
  on tables whose groups close by bytes.
- Directions to weigh: one pass that checks and builds the entries together when the scan
  wants codes; the built dictionary kept with the cached chunk (its memory counted in the
  cache's charge); `slice_at` without a generic unpack per offset; groups that close by
  rows for narrow projections.
- When closed: the per-group cost of a dictionary is one pass over its entries, measured
  on `GROUP BY` and a full scan of a slot with 1 000 values per group, with the selective
  reads of ISS-0087 not slower.
