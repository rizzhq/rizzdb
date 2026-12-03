---
id: ISS-0055
title: "A filtered column scan's row set: group meta, DICT Int64 and dense sets"
status: done
closed: 2026-12-03
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0052
created: 2026-12-03
---

# ISS-0055 — A filtered column scan's row set: group meta, DICT Int64 and dense sets

## Goal

- The demo's wide price range in a category (`wide-range`, 91 ms deployed, E4 limit 40 ms)
  spends 80% of its instructions building the range's row set by a filtered scan of the price
  column (480k of 1M rows: the category is a facet selection, so the range is needed over the
  whole table). A profile showed costs beside the filter itself: each group's meta (its zones
  a heap slice) copied at every load and every slice, a DICT Int64 chunk decoded entry per
  slot, the code-domain filter's output vectors grown value by value, and the row set built
  one push per value.
- General case: every column scan (the meta), every decode of a dictionary-encoded integer
  column, and every set built from sorted row ids (ranges, scans) that is dense.

## Behavior

- **Group meta read in place:** a loaded group holds its run's handle and index, not a copy
  of its `GroupMeta`.
- **DICT Int64 decode:** `ValueChunk::decode_range` over at least `k` slots decodes and checks
  (G12) each entry once and shares it; codes are checked (G8) and folded per slot as before.
- **`select_i64`** reserves its output for the range.
- **`Candidates::from_sorted`:** a 2^32 chunk's values that are dense (more than 4,096, at
  least one per 16 of their span) are built through their bits (`from_lsb0_bytes`, which
  picks array or bitmap containers), others as before; values out of order or repeated are
  still inserted.
- Results unchanged.

## Tests

- `pbitmap::tests::from_sorted_builds_dense_and_sparse_sets` (dense runs over several
  containers and a 2^32 boundary, sparse, out of order, repeats; mutation-checked: a bit off
  by one fails it) and the `Candidates` proptest.
- `encoding::tests::dict_i64_decode_shares_entries_and_checks_codes` (both sides of the
  cutoff, NULLs, a code ≥ k is G8) and the encoding proptests (`random_access_equals_decode`,
  Int64 with repeats gives DICT chunks).
- The column scan's suites (`colscan`, the differentials) for the meta.

## Outcome

Delivered as specified. Locally (release, `ShopApp::list_products` over the demo image):
`wide-range` 2.10 → 1.46 G instructions per 5 requests (callgrind), 50.7 → ~38 ms
(30 runs, noisy ±3 ms); `narrow-range` and the presets unchanged within noise. That is not yet
the E4 target for `wide-range` deployed (~1.7× local): the rest is the filter pass over 1M
values and the facet counts. The deployed figure comes with the next measure. Gate: the fast
tier and the tests above.
