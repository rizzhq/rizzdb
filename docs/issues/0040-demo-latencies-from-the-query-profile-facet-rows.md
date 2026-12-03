---
id: ISS-0040
title: "Demo latencies from the query profile: `facet_rows` pages from the row set, wide ranges from the column, two-step ordered pages, typed sparse aggregation"
status: done
depends: [ISS-0035, ISS-0041]
---

# ISS-0040 — Demo latencies from the query profile: `facet_rows` pages from the row set, wide ranges from the column, two-step ordered pages, typed sparse aggregation

## Outcome

`facet_rows` pages from the query's row set without reading the matching rows (BM25 within it,
the sort column's bitmap values, an ordered index walked within it, or the rows' sort column
alone); a wide facet range of a column table is read from the column; an ordered page under a
filter reads whole rows only for the entries that pass; one integer `GROUP BY` key of any span
folds typed. Demo, locally (warm medians): a sorted search page 37 → 6 ms, a wide range's facets
138–175 → 43–50 ms, an ordered page under a price range 34 → 3 ms, "top 10 products" 238 → 113
ms.

## Specs

Phases [68](../archive/phases/phase-68-demo-latencies.md)
