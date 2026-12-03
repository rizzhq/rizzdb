---
id: ISS-0048
title: "`facet_rows` for a late set"
status: done
closed: 2026-12-03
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

## Behavior

Not the walk from the set's extreme key: the demo's rows are not clustered by the sort
column's groups (a category's products are spread over the table), so zone maps give no
bound, and no banded position holds the price. Instead the fallback and the walk's waste
became cheap, for every page of a set by an ordered column:

- **The walk's bound:** four times the entries a uniform spread of the set needs (at least
  4,096, at most an eighth of the set, as before), so a walk that fails stops early (the
  demo's: 24,320 → 4,096 entries).
- **The page from the fetched sort column:** one pass with a buffer of `2 · take_n` rows, cut
  to the best `take_n` when full; a row after the kept `take_n`-th costs one comparison
  (before: a selection over every row's position).
- **The fetch of a column by row ids** (`multi_point_read_columns`, every bitmap fetch of a
  column table): a FOR chunk without NULLs is gathered word-wise (`ValueChunk::gather`, the
  checks of `decode_range`), and a run's key bounds compare as numbers for 8-byte row keys.

## Tests

- `facade_and_server::facet_rows_pages_*` (both storages; sort columns with ties, pages from
  the first to past the end, sets of hundreds to thousands of rows): the pages equal the model's.
  Mutation-checked: a cut threshold below the `take_n`-th row fails them.
- `encoding::tests::for_gather_equals_values_at_every_width` (widths up to 64, the byte-wise
  tail) and `iter::tests::cmp_row_key_is_the_byte_order`; the fetch differentials
  (`column_gather_equals_per_key`).

## Outcome

Delivered as amended above. Locally (release, `ShopApp::list_products` over the demo image,
warm, the request's row query profile): `search-price-desc` 23.3 → 11.8 ms (walk 7.1 → 2.2,
fetch 9.3 → 5.6, sort 4.9 → 2.2), the whole request ~30 → 17 ms. The deployed figure comes
with the next measure (~1.7× local would be ~29 ms, E4 limit 40). Gate: the fast tier and the
tests above.

