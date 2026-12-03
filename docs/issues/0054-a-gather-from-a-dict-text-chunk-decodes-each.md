---
id: ISS-0054
title: "A gather from a DICT Text chunk decodes each entry once"
status: done
closed: 2026-12-03
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0052
created: 2026-12-03
---

# ISS-0054 — A gather from a DICT Text chunk decodes each entry once

## Goal

- The demo's "Laptops by CPU/RAM" preset took 92 ms locally (178 ms deployed, E4 limit
  150 ms). A profile showed 440M of its instructions in the bitmap fetch: `ValueChunk::gather`
  decoded and checked the dictionary entry of every gathered slot and allocated a string per
  row, though a chunk has few distinct entries.
- General case: any gather (fetch by row ids, a late materialization) of a dictionary-encoded
  text column over more slots than the chunk has entries.

## Behavior

- `ValueChunk::gather` on a DICT Text chunk with `k ≤ 4 · |sel|` decodes each entry it meets
  once (the same G9/G12 checks) and pushes the shared value for every slot that holds it;
  a code ≥ k stays G8. Other chunks and a gather of few slots against many entries keep the
  per-slot path. The values gathered are unchanged.

## Tests

- `encoding::tests::dict_text_gather_shares_entries_and_checks_codes`: both paths (k = 10,
  one to 64 slots, NULLs) equal the per-slot values; a planted code ≥ k is G8 on the shared
  path.
- The existing `gather_equals_decode_then_gather` proptest (Text with repeats gives DICT
  chunks) and `column_gather_equals_per_key`.

## Outcome

Delivered as specified. Locally (release, `ShopApp` over the demo image, 20 runs after a
warm-up, per-run medians): the Laptops preset 92.3 → 56.4 ms; the other presets within
noise (stats 77 → 81, wide 49 → 45, price-desc 27 → 32 ms, unchanged code paths for those
columns' encodings). The deployed figure comes with the next measure of MS-0006's protocol
(E4). Gate: the fast tier (`cargo nextest run --workspace --profile ci`) and the new test.
