---
id: ISS-0057
title: "A hash join's build-side text gathered as a dictionary"
status: done
closed: 2026-12-03
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0052
created: 2026-12-03
---

# ISS-0057 — A hash join's build-side text gathered as a dictionary

## Goal

- The demo's "Category price stats" preset (1M products joined to 8 categories, grouped by the
  category's name) is ~140 ms deployed against E4's 150 ms: 36 ms of its ~80 ms locally is the
  aggregate's grouping by the joined text, 16 ms the probe's gather of it.
- General case: a streamed hash join whose build side's text columns are gathered into every
  probe batch (an `Arc` clone, an atomic increment, per output row) and grouped by afterwards
  (a hash of each row's string): any star join grouped by a dimension's attribute.

## Behavior

- A streamed hash join's build-side text columns (not its keys) are turned once into
  dictionary columns of their distinct strings (`Column::to_dict`): a probe batch's gather
  copies a `u32` code, and a grouping by the column takes the dictionary's codes (the
  aggregate's existing `Dict` path). Values, NULLs and results unchanged.

## Tests

- `batch::tests::to_dict_keeps_values_and_orders_codes`: values, validity, sorted codes, a
  gather equal to the text column's; `None` for another representation.
- The query differentials (joins, grouped joins, every path) unchanged.

## Outcome

Delivered as specified. Locally (release, the 1M image, `run_readonly_sql` of the preset,
20 runs): 75 → 55 ms (the aggregate 36 → 14 ms). The deployed figure comes with the next
measure of MS-0006. Gate: the fast tier and the query differentials.
