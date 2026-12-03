# Phase 70 — A Column Chunk Is Checked in One Pass at the Cache Insert (`#42`)

- **Status:** Closed (2026-12-03; fast tier, local checks only; the full phase-close checks were
  still running at this commit)
- **Roadmap item:** `#42` (bulk row reads by a bitmap and the first reads after a start; its
  other items are split into `#44`)
- **Goal:** On the deployed demo (Cloud Run, 1 vCPU / 512 MiB) the playground's "Laptops by
  CPU/RAM" (170,627 rows of the column table `products` read by a bitmap) took 1.26 s, 1.22 s
  again a minute later, and 157 ms only when repeated at once; the first sorted pages after a
  start took 226–338 ms against 25–34 ms warm. A profile of the cold query (callgrind) showed
  90 % of it in `RunHandle::read_chunk`: a chunk that enters the cache from a point read was
  decoded whole twice before any row was read from it.

## Behavior

- **One pass** (`ValueChunk::full_zoned`, used by `RunHandle::read_chunk` for a cached
  chunk): the full check (G7–G12) and the zone rule (G13) in the fused check's single decode,
  as a scan and the group check already do, instead of `ValueChunk::full` followed by
  `check_zone` (a second decode into a column and a `Value` per slot). A PLAIN Text slot,
  exempt from the fused G13, takes its zone from the values the pass decoded. A slot without
  zones given one, or a zoned slot given none, fails G13 after the chunk's own rules.
- **A DICT Text chunk is checked without building its values**
  (`ValueChunk::fold_dict_text`): every code (G8), and each dictionary entry the codes use
  once (G9, G12), instead of an allocated string per slot.
- The rules checked and what a reader of a cached chunk may assume are unchanged
  (ADR 0034 decision 5: `Checked::Full` at the cache insert).

## Tests

- `encoding::tests::the_one_pass_check_equals_the_full_check_and_the_zone` (proptest; 30,000
  cases locally, 256 by default): `full_zoned` accepts exactly what `full` then `check_zone`
  accept, for every type and encoding with NULLs, with the chunk's own zone, another chunk's
  zone and the zone's presence flipped, and for the chunk with one byte changed under a
  recomputed CRC; what both reject for G13 they reject together; an accepted chunk decodes the
  same.
- `encoding::tests::fused_check_folds_contiguous_slices`: each planted violation (G7 base,
  width, padding; G8 use, sort, code width; G9; G13) fails the one pass with the same rule.
- Mutation-checked: five faults in the new code (dictionary text unchecked, NULLs not folded,
  the PLAIN zone unchecked, the zone's presence unchecked, codes not folded) each fail them.

## Outcome

- Delivered as specified. Local container, the 1M-product demo database, the first request
  after a start (median of three starts; the file cache of the OS warm) and warm (median of
  five), Phase 69 binary against this one:

  | Request (all engine operations) | Cold before | Cold after | Warm before | Warm after |
  | --- | --- | --- | --- | --- |
  | SQL "Laptops by CPU/RAM" | 633 ms | 128 ms | 86 ms | 85 ms |
  | `q=headphones&sort=-price` | 94 ms | 58 ms | 24 ms | 23 ms |
  | `q=headphones&sort=id` | 73 ms | 33 ms | 22 ms | 19 ms |
  | `q=headphones&sort=price` | 34 ms | 14 ms | 11 ms | 8 ms |
  | `category=2&min_price=10000&max_price=12000` | 117 ms | 44 ms | 38 ms | 29 ms |
  | `category=2&min_price=10000&max_price=90000` | 74 ms | 55 ms | 46 ms | 45 ms |

  The same query after other requests had evicted two thirds of its chunks: 588 → 163 ms.
- The deployed demo (revision `3316a8a`, a new instance, engine time): "Laptops by CPU/RAM"
  first 614 ms (`file_read` 366 ms, `bitmap_scan` 208 ms; before 1.26 s with `bitmap_scan`
  840 ms), after other requests 382 ms (before 1.22 s), repeated 139–171 ms; the first sorted
  pages 132 and 126 ms (before 338 and 226 ms). One reading each; warm times varied more
  than between the two revisions.
- **Not done** (`#44` unless noted):
  - What is left of a first read on the deployed instance is the file reads: 9,903 reads of
    about 700 bytes take 366 ms there (13 ms locally). Read a group's chunks, or adjacent
    chunks, in one read.
  - The block cache of the demo (16 MiB, a quarter of its 64 MiB budget) still does not hold
    one such query's chunks beside the other requests'; a miss is now cheaper, not rarer.
  - The cold start that took 16.6 s once in 40 starts is unexplained.
  - The other items of `#42`: row scans past the block cache, sorted pages of a late set, the
    narrow range's facet counts, the aggregate's output rows.
