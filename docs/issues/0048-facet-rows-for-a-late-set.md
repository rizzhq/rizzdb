---
id: ISS-0048
title: "`facet_rows` for a late set"
status: planned
priority: P1
milestone: MS-0006
depends: [ISS-0040, ISS-0052]
split-from: ISS-0044
created: 2026-12-03
---

# ISS-0048 — `facet_rows` for a late set

## Goal

- `facet_rows` by an ordered index abandons the walk when the set's rows lie late in the
  order ("headphones" by price descending: 25k entries walked, then the sort column of
  170k rows, ~27 ms against ~5 ms ascending). Start the walk at the set's extreme key (zone
  maps, or the bitmap of a banded position).
- General case: an ordered walk filtered by a set whose rows cluster anywhere in the order.
