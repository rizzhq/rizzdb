---
id: ISS-0059
title: "A band's edge rows are read only where the request's equalities keep them"
status: done
closed: 2026-12-04
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0056
created: 2026-12-04
---

# ISS-0059 — A band's edge rows are read only where the request's equalities keep them

## Goal

- E2 (the first request of a fresh instance ≤ 300 ms) is missed by the narrow price range
  within a category: 351 ms deployed (6bdd48b), 4,773 file reads, 15,614 rows fetched. A banded
  range (ADR-0044) answers the whole bands from the band index and fetches the rows of the two
  edge bands to test the bound; it fetched the edge bands' rows across the whole table, though
  only those that the request's equality conditions keep (here: the category) can match.
- When closed: the edge-row fetch is restricted by the request's exact conditions on other
  columns, for every banded facet request with equalities.

## Behavior

- `banded_ranges` takes the request's exact (equality) conditions; the edge request selects the
  edge band's rows and, intersected, the rows of each exact condition. Results are unchanged.

## Tests

- `facet_paths::banded_ranges_equal_the_oracle` (lsm and column): the results equal the oracle,
  and a range with an equality on another column fetches under a third of the edge rows the
  range alone fetches (631 without; mutation-checked: with the conditions dropped both read 631).

## Outcome

Delivered as specified. The Goal's case was misread: the demo's narrow range selects its
category as a disjunctive selection (its own facet is counted without it), not an exact
condition, so this left its reads unchanged (4,776 cold on a laptop). Its edge band, cut by
the inclusive upper bound, is answered by ISS-0060.
