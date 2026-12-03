---
id: ISS-0056
title: "A price range by its bands"
status: done
closed: 2026-12-03
priority: P1
milestone: MS-0006
depends: []
adrs: [ADR-0044]
split-from: ISS-0052
created: 2026-12-03
---

# ISS-0056 — A price range by its bands

## Goal

- The demo's wide price range within a category (`wide-range`: 91 ms deployed, ~35 ms on a
  laptop after ISS-0055; E4 limit 40 ms) builds the range's rows over the whole table (480k of
  1M; the category is a disjunctive selection) by a filtered scan of the price column.
- General case: a facet request's range conjunct on a column whose range holds a large share
  of the table, in any workload with a numeric facet (price, date, rating) filtered by ranges.

## Behavior

ADR-0044:

- A facet request's range conjuncts on a column a banded bitmap position holds become a bitmap
  condition on the bands the range touches; the rows of its edge bands (at most two) whose
  value lies outside the range are read and left out (`rows_not`). Not when the edge bands'
  rows cannot be had as a set (own writes, an index not covering), are more than half the
  table, the range touches no band, or the request reaches the column by value (an equality,
  a selection or count by value: one column, one position): then as before (ordered index,
  column scan).
- SQL: `CREATE INDEX … USING BITMAP (…, col BANDS (b1, …))`.
- The demo's facets index gains `price_cents` in $20 bands up to $5,000 (its 16th position;
  250 bounds): its own configuration, so the storefront's price slider (steps of $10) touches
  at most two edge bands.

## Tests

- `facet_paths::banded_ranges::{lsm, column}`: ranges with and without edge bands, open on
  either side, beyond the values, with a selection, with an equality; rows committed after the
  index's install (rechecked); own writes (not by bands): every path equals the oracle, the
  automatic path is `Bitmap` and names the banded condition; a range whose edge bands hold most
  rows is not answered by bands. Mutation-checked: edge bands taken as inside fail it.
- `sql::create_index_with_bands`: banded positions alone and among others (Int64, Date), their
  bounds stored; descending bounds, values of another type, `BANDS` on an ordered index and an
  empty list refused.

## Outcome

Delivered as specified. Locally (release, `ShopApp::list_products` over a freshly seeded demo
image with the banded position, 30 runs): `wide-range` ~35 → 15.8 ms (the facet request
11.3 ms: counts 8.1, the edge band's 8,902 rows 2.7; before: a 21 ms scan); `narrow-range`,
`category-filters`, `search-price-desc` unchanged within noise; the image's open time
unchanged (~0.5 s, the position persisted, +2 MB). The deployed figure comes with the next
measure of MS-0006. Gate: the fast tier and the tests above.
