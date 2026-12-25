---
id: IS-vx20
title: "Hierarchical roaring-bitmap level-trees for numeric range facets"
status: planned
priority: P2
depends: []
created: 2026-12-24
---

# IS-vx20 — Hierarchical roaring-bitmap level-trees for numeric range facets

## Goal

Current segmented bitmap indexes (`crates/rizzdb-index/src/pbitmap/`) maintain one roaring bitmap per distinct value (or coarse numeric band), so range predicates over high-cardinality numeric columns (e.g. `price_cents BETWEEN 50000 AND 150000`) either union many distinct-value bitmaps or fall back to ordered-index / columnar scans with row rechecks.

Design a future format-versioned hierarchical roaring-bitmap level-tree (multi-level prefix-grouped roaring bitmaps, e.g. fanout 16/64) so arbitrary numeric range queries `col BETWEEN lo AND hi` are answered by unioning `O(log N)` pre-aggregated internal-node bitmaps without touching individual leaf values or scanning raw rows.

## References

- `refs/meilisearch/crates/milli/src/search/facet/facet_range_search.rs`: `FacetGroupKey` multi-level roaring-bitmap tree answering arbitrary numeric/string range facet queries in `O(log N)` bitmap unions.
- `refs/tantivy/src/fastfield/`: columnar fast-field range pruning and hybrid bitmap/range evaluation.

## Behavior

- Planned future enhancement (requires on-disk index format version bump and dedicated ADR before implementation):
  - Maintain hierarchical summary bitmaps over sorted leaf value buckets per bitmap segment, bounding write amplification via segment-level compaction/merge rather than synchronous per-write tree updates.
  - Answer `BETWEEN` / `<` / `<=` / `>` / `>=` predicates by descending the level tree and OR-ing at most `O(branching_factor * log N)` disjoint covering bitmaps.
  - Integrate with `access::bitmap_conds` and `FacetRequest` cost estimation so range + equality + JSON-facet intersections stay purely in roaring-bitmap space.

## Tests

- Differential range-query and facet-count tests against `TableColumnsScan` across uniform, skewed, empty, boundary, and uncommitted-write workloads once scheduled and implemented.
