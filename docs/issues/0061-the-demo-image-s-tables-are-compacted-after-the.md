---
id: ISS-0061
title: "The demo image's tables are compacted after the seed: deep row groups"
status: done
closed: 2026-12-04
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0052
created: 2026-12-04
---

# ISS-0061 — The demo image's tables are compacted after the seed: deep row groups

## Goal

- E2 (the first request of a fresh instance ≤ 300 ms) is missed by the requests that scan the
  products' columns (deployed on 99951e9, medians: wide range 358 ms, search page 3 314,
  "Category price stats" 301, "Laptops by CPU/RAM" 437). The seed inserts the products in key
  order, so every flush is moved down by an edit only (a trivial move) and keeps a flush's row
  groups (`group_bytes` 64 KiB shallow): ~300 products a group, 3,300 groups, and a scan of
  two columns reads one ~1.4 KiB span per group (3,749 file reads for the stats preset), each
  a latency-bound read on the deployed image. Deep groups (512 KiB) hold ~8 times as many rows.
- When closed: the database has a public way to rewrite a table's runs once
  (`Database::compact_table`, over the engine's `lsm_compact_all`), the demo's seed compacts
  `products`, `orders` and `order_items` before its checkpoint, and its image holds no
  replaced run.

## Behavior

- `Database::compact_table(name)`: a flushing checkpoint, then every run of the table's row
  tree rewritten once; unknown table → error. Results are unchanged.
- The demo's seed calls it for its three large tables; `--seed-only` closes, reopens once (the
  open's new manifest lets the replaced runs be deleted) and closes.

## Tests

- `facade_and_server::compact_table_rewrites_flushed_runs_into_larger_row_groups`: a column
  table loaded in 8 checkpointed batches of increasing keys; after `compact_table` the same
  `SUM`/`COUNT`, and a scan reads at most a quarter of the chunks (16 before; mutation-checked:
  without the rewrite 16 after); an unknown table is refused.

## Outcome

Delivered as specified. 1M seed: 68 → 71 s; the image 505 → 494 MB, 160 → 115 run files (a
seed without the reopen left 56 replaced runs, 86 MB). Cold first requests on a laptop
(page cache dropped, `scratchpad cold.py`), before (this commit's parent, with ISS-0060) →
after: "Category price stats" 166 → 87 ms (3,749 → 826 reads), "Laptops by CPU/RAM" 385 → 77
ms (3,300 → 414), search by price descending 186 → 57 ms (3,419 → 679); point and list
requests read larger chunks (product 25 → 148 KB, category with price order 0.4 → 2.0 MB,
30 ms). Warm E4 medians locally unchanged (all storefront ≤ 27 ms, presets ≤ 43 ms). The
deployed figures are recorded in the MS-0006 measurement.
