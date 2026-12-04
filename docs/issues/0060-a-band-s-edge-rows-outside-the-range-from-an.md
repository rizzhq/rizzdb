---
id: ISS-0060
title: "A band's edge rows outside the range from an ordered index"
status: done
closed: 2026-12-04
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0056
created: 2026-12-04
---

# ISS-0060 — A band's edge rows outside the range from an ordered index

## Goal

- E2 (the first request of a fresh instance ≤ 300 ms) is missed by the demo's narrow price
  range: 351 ms deployed (6bdd48b). Its bounds ($100 to $120) lie on band bounds, but the upper
  bound is inclusive, so the band from $120 is an edge band: its ~15,600 rows across every
  category (the category is a disjunctive selection, counted without itself) are fetched by
  row to find the few at exactly $120 (cold on a laptop: 4,776 file reads, 212 ms). Any range
  whose bounds cut a band costs a fetch of that band's rows.
- When closed: when an ordered index leading with the banded column is readable, the edge
  rows outside the range are the edge rows less that index's entries in the edge bands' parts
  of the range (contiguous entries, no row read); else they are read by row as before.

## Behavior

- `banded_ranges` (ADR-0044): per edge band, the ordered index range `[band's lower bound,
  band's upper bound)` tightened by the request's range; the union of their rows is removed
  from the edge rows. Results are unchanged; the plan is unchanged.

## Tests

- `facet_paths::banded_ranges_equal_the_oracle` gains variants with ordered indexes
  (`lsm_ordered`, `column_ordered`): every query equals the oracle (current and own writes),
  a range with two edge bands (on `id`, bands 400/800/1 200) equals it, and the edge rows are
  fetched zero times (mutation-checked: reading only the first edge band's entries fails the
  oracle on the two-edge range).

## Outcome

Delivered as specified. Cold first requests on a laptop (pristine 1M image, page cache
dropped, `scratchpad cold.py`), before → after: narrow range 212 → 23 ms (facet request
3,269 → 1 file read), wide range 183 → 28 ms (3,657 → 440 reads), category with a price
filter unchanged (18 ms). Responses equal the previous build's on five ranges. The deployed
figure is recorded in the MS-0006 measurement.
