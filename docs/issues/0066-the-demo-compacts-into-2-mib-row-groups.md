---
id: ISS-0066
title: "The demo compacts into 2 MiB row groups"
status: in-progress
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0063
created: 2026-12-04
---

# ISS-0066 — The demo compacts into 2 MiB row groups

## Goal

- E2: the first requests of a fresh instance are their file reads. Deployed (4d3ca75, run
  47268184745) the stats preset reads 826 chunks in 109-307 ms, the Laptops preset 414 in
  206-283 ms (334 ms median, missed), search by price descending 679 in 130-253 ms. The read-
  ahead (ISS-0063) and a second vCPU (ISS-0065) did not shorten them: the image's disk serves
  one or two reads at a time. Products' compacted groups close at 512 KiB, ~2,400 of its wide
  rows, so a scan of two of its 23 columns reads ~2.3 KB chunks.
- When closed: an embedder can set the row group size of compacted column runs
  (`DatabaseConfig::column_group_bytes`), and the demo sets 2 MiB.

## Behavior

- `DatabaseConfig::column_group_bytes: Option<usize>` sets the deep group bound
  (`LsmConfig::group_bytes[1]`); `None` keeps the engine default (512 KiB).
- The demo opens with 2 MiB; its seed's `compact_table` writes the products and order runs
  with it.

## Tests

- `facade_and_server::compact_table_rewrites_flushed_runs_into_larger_row_groups`: with
  `column_group_bytes` 2 MiB a compacted scan reads at most a third of the chunks of the
  default (mutation-checked: with the option ignored it fails).

## Cold reads, 1M image, local (cold.py, page cache dropped)

| request | 512 KiB: reads, bytes | 2 MiB: reads, bytes |
| --- | --- | --- |
| stats preset | 826, 1.90 MB | 209, 1.62 MB |
| Laptops preset | 414, 5.04 MB | 105, 4.46 MB |
| search price desc | 679, 3.02 MB | 244, 2.65 MB |
| search page 3 | 435, 1.64 MB | 126, 2.25 MB |
| product | 24, 0.15 MB | 24, 0.47 MB |
| narrow range | 642, 3.89 MB | 362, 7.63 MB |
| category filters | 371, 2.59 MB | 217, 5.24 MB |
| analytics | 269, 2.37 MB | 231, 5.61 MB |
