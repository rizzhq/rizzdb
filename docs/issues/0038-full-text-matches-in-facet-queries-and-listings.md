---
id: ISS-0038
title: "Full-text matches in facet queries and listings, plural stemming"
status: done
depends: [ISS-0030]
---

# ISS-0038 — Full-text matches in facet queries and listings, plural stemming

## Outcome

A facet query can be restricted to a full-text match (`FacetQuery::matching`; the match set is
part of the bitmap request), and `facet_rows` lists its rows sorted, paged or by BM25; the
full-text index stems plurals. The demo's search is exact (total, facets, every page) instead of
a 400-row sample, and finds categories through a `tags` column.

## Specs

Phases [63](../archive/phases/phase-63-full-text-facets-and-stemming.md)
