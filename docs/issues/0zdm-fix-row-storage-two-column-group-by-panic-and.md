---
id: ISS-0zdm
title: "Fix row-storage two-column GROUP BY panic and column-storage nullable LIKE rank panic"
status: planned
priority: P0
milestone: MS-0021
depends: []
created: 2026-12-11
---

# ISS-0zdm — Fix row-storage two-column GROUP BY panic and column-storage nullable LIKE rank panic

## Goal

Two reproduced P0 SQL query panics from [2026-12-11-claude.md](../reviews/2026-12-11-claude.md)
(Findings 3 and 4):

1. **Row-storage two-column `GROUP BY` panic (`crates/rizzdb-query/src/aggregate.rs:811-828`):**
   `groups_by_hash` reuses cached `CodeTexts` without checking `extra().is_empty()`, causing an
   out-of-bounds index panic after text-column updates introducing values outside the flushed
   dictionary.
2. **Column-storage nullable `LIKE` rank panic (`crates/rizzdb-lsm/src/encoding/select.rs:343`):**
   when non-null value count is an exact multiple of 512 (`RANK_SLOTS`), `data_index(r.end)` indexes
   one past the end.

Fix both defects and add deterministic regression tests crossing dictionary-extra and 512-row rank
boundaries on both row and column storage.
