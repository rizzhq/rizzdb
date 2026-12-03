---
id: ISS-0035
title: "Range facets from ordered indexes & dense counts for a small `E`"
status: done
depends: []
---

# ISS-0035 — Range facets from ordered indexes & dense counts for a small `E`

## Outcome

A facet range conjunct an ordered index answers becomes a row set (or the rows outside it,
`FacetRequest::rows_not`), so the request stays on bitmaps; sparse chunks of `E` are counted
against a dense bitset. Demo range facets 1.7 s → 46 ms (`Scan`) and 240 ms → 73 ms (`Fetch`)
locally, a category and brand 82 → 36 ms.

## Specs

Phases [66](../archive/phases/phase-66-range-facets-from-ordered-indexes.md)
