---
id: ISS-0066
title: "The demo compacts into 2 MiB row groups"
status: done
closed: 2026-12-04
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

## Outcome

Not adopted: deployed, measured, reverted (the option and the demo setting). Full measurement
of bc76a2c (run 47274270935) against 4d3ca75 (run 47268184745), E2 medians of 3 with each
reading's file reads:

| request | 512 KiB: ms (reads, file_read ms) | 2 MiB: ms (reads, file_read ms) |
| --- | --- | --- |
| stats preset | 292 (826, 109-254) | 289 (210, 176-217) |
| Laptops preset | 335 (414, 206-283) | 324 (105, 220-245) |
| search price desc | 293 (679, 130-253) | 354 (244, 205-293) |
| search page 3 | 212 (435, 96-270) | 322 (126, 224-302) |

A quarter of the reads took as long: the deployed first-request reads are not priced by
their count (nor by their bytes: 1.6 MB and 4.5 MB both ~200 ms). They behave as the first
touch of the image's file regions a request spans (a scan of two columns spans the table's
whole files), which a group size does not change. E1, E3, E4, E5 stayed met.
