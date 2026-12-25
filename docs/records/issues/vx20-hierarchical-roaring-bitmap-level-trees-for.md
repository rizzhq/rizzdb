---
id: IS-vx20
title: "Hierarchical roaring-bitmap level-trees for numeric range facets"
status: done
priority: P2
depends: []
created: 2026-12-24
adrs: [ADR-0083]
closed: 2026-12-25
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

## Outcome

- Upgraded bitmap segment metadata to `FORMAT_VERSION = 2` (backwards-compatible with v1
  segments) in `crates/rizzdb-index/src/segment/bitmap.rs` and amended `ADR-0083`:
  - Added streaming bottom-up hierarchical roaring-bitmap level-tree construction
    (`LEVEL_FANOUT = 4`, `O(log N)` streaming RAM) in `BitmapSegmentWriter` for durable base
    segments (enabled in `flush_delta_to_segment`, `merge_bitmap_segments`, and
    `BitmapBulkBuilder::write_segment`; omitted on delta segments and temporary spills).
  - Added CRC-32C-verified, `BlockCache`-cached `LevelNodeBitmap` reading, top-down
    `range_union` / `range_union_with_stats` (handling at most 2 edge leaf blocks + `O(log N)`
    summary nodes and excluding `Value::Null`), and zero-I/O `range_cardinality_upper_bound`.
- Added first-class `FacetSelect::range` and `FacetSelect::matches` in
  `crates/rizzdb-index/src/facets.rs` (with `FacetPlan::new` bound validation) and wired
  `BitmapSnapshot::range_candidates`, `range_cardinality`, and `select_candidates` /
  `select_cardinality` (exact chronological signed-delta evaluation + MVCC `dirty_after`) across
  `crates/rizzdb-index/src/segment/eval.rs`.
- Wired `FacetSelect::range` into `crates/rizzdb-exec/src/access.rs`:
  - `bitmap_conds` now answers unbanded range predicates directly via `FacetSelect::range` and
    zero-I/O `bitmap_estimate`, removing the legacy 256-value discrete cap and full-index
    `facet_counts` scan.
  - `banded_bitmap_rows` emits `FacetSelect::range` for contiguous interior `BANDS(...)` spans.
- Added unit, property, and end-to-end SQL tests:
  - `level_tree_range_union_sublinear_reads_exactness_and_corruption` and extended
    `segmented_bitmap_matches_oracle_across_flushes_merges_and_mvcc` in
    `crates/rizzdb-index/src/segment/tests.rs`.
  - `hierarchical_bitmap_level_tree_high_card_and_banded_range_facets_parity` in
    `crates/rizzdb-query/tests/fast/sql/json_facets.rs` covering 450-value unbanded and 32-band
    banded range facets across `row`/`column` storage, checkpoint reopen, mutations, and MVCC.
- Verified with `scripts/check-closeout.py --pre-push`.
