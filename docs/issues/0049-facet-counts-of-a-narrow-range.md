---
id: ISS-0049
title: "Facet counts of a narrow range"
status: done
closed: 2026-12-03
priority: P1
milestone: MS-0006
depends: [ISS-0035, ISS-0052]
split-from: ISS-0044
created: 2026-12-03
---

# ISS-0049 — Facet counts of a narrow range

## Goal

- The facet counts of a narrow price range within a category (2,391 rows) take 32 ms; profile
  the range conjunct's ordered read.
- General case: a selective range conjunct combined with an equality, in any table.

## Behavior

- **A small `E` against every value of a position** (`DenseCandidates::and_len`, the clean
  counts of `facet_counts`): a sparse chunk of `E` (at most 4,096 rows) is kept as its
  complement in the chunk (a bitmap container), and a value chunk `c` of at most 4,096 rows is
  counted as `|c| − |c ∩ ē|`, roaring's loop of one bit test per value over the array, instead
  of a bit test per value through the bitmap's iterator. The cost of a position stays one bit
  test per row of the chunks `E` touches, at about a quarter of the instructions.
- **Each distinct `E` once:** a counted position without a selection on its own column has
  `E_all`; `facet_counts` builds each distinct `E_c` (and its prepared `E_c − X`) once instead of
  once per counted position (15 positions, at most three distinct sets, in the demo's requests
  with two selections).
- The counts are unchanged; so are the paths and the recheck.

## Tests

- `pbitmap::tests` (the proptest of `Candidates` against a set oracle, and
  `dense_candidates_count_sparse_and_dense_chunks`): the prepared form counts like
  `Candidates::and_len` for sparse and dense chunks on both sides.
- The facet oracles of `rizzdb-txn` (`facets`, `facet_cross_check`, `facet_positions`,
  `differential`) and `rizzdb-query` (`facet_paths`, `facet_bands`): filtered, disjunctive
  counts with selections on several positions equal a scan.

## Outcome

- Delivered as specified. Local quick check (this container, the 1M-product demo database,
  warm, one CPU, `ShopApp::list_products` repeated 30 times; engine time of the request):

  | Request | Before | After |
  | --- | --- | --- |
  | `category=1&brand=NordTech&s2=64 GB` (E4 `category-filters`) | 39.4 ms | 9.0 ms |
  | `category=2&min_price=10000&max_price=12000` (E4 `narrow-range`) | 37.2 ms | 16.2 ms |
  | `category=2&min_price=10000&max_price=90000` (`wide-range`) | 56.6 ms | 48.1 ms |

  Instructions of `category-filters` (callgrind, three requests): 945 M → 372 M after the
  complement, then the distinct sets. Deployed figures: the milestone's next `measure` run
  (MS-0006 E4; the deployed instance took about 1.6× the local time in `iss52-deployed-1`).
- What is left of `narrow-range` (callgrind, warm): the counts' bit tests (45 %; one per row of
  the touched chunks per position, whatever the size of `E`), the price range's ordered read
  (29 %) and the page's query (20 %). A count cheaper than the touched chunks' rows needs a
  row-to-value map per position; not needed for E4 now.
- Gate: the tests above; `cargo nextest run --workspace --profile ci`.
