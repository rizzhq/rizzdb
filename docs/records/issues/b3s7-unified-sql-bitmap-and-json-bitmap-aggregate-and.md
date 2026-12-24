---
id: IS-b3s7
title: "Unified SQL bitmap and JSON-bitmap aggregate and facet pushdown"
status: planned
priority: P1
milestone: MS-0046
depends: [IS-8kbr]
created: 2026-12-24
---

# IS-b3s7 — Unified SQL bitmap and JSON-bitmap aggregate and facet pushdown

## Goal

Eliminate full-table scans and row-by-row JSON re-parsing for SQL facet and count queries over
bitmap-indexed scalar and JSON columns by routing SQL aggregates through RizzDB's existing unified
bitmap / JSON-bitmap index layer (matching `refs/meilisearch/crates/milli/src/search/facet/facet_distribution.rs`
and reusing `Txn::try_facet_counts_filtered` / `Txn::json_bitmap_facet_counts`).

## Scope

- Expose MVCC-exact bitmap and JSON-bitmap count/facet execution on `rizzdb_exec::storage::Storage`.
- Route SQL `SELECT <col>, COUNT(*) FROM t WHERE ... GROUP BY <col>` and
  `SELECT <json>->>'path', COUNT(*) FROM t WHERE ... GROUP BY <json>->>'path'` through bitmap /
  JSON-bitmap intersection whenever predicates and the grouping key are covered by bitmap,
  JSON-bitmap, ordered, or FTS candidate sets (preserving exact MVCC snapshot visibility, overlay
  mutations/tombstones, `NULL` groups, and fallback when uncovered).
- Support exact `COUNT(*)` directly from `Read::Bitmap` when residual predicates are empty, enable
  banded bitmap predicates (`BANDS(...)`) in `access.rs` (e.g., range filters on `price_cents` or
  `stock`), and eliminate full JSON reconstruction/re-parsing on `Read::Bitmap`/`Read::Index`/
  `Read::Rows` when shredded JSON subcolumns are available.
- Verify with PG 19 differential, MVCC concurrent-write/overlay, and `pgwire` tests.
