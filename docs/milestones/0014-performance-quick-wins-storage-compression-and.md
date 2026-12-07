---
id: MS-0014
title: "Performance quick wins, storage compression and footprint"
status: planned
created: 2026-12-07
---

# MS-0014 — Performance quick wins, storage compression and footprint

## Goal

Close the highest-ROI performance and disk-footprint gaps measured in the 2026-12-07 multi-domain
audit ([perf-audit-2026-12.md](../experiments/perf-audit-2026-12.md)) and MS-0008 carry-overs:

- **3–5× smaller on-disk footprint** across column-primary, row-primary, and ordered-index runs via
  FSST string compression + RLE (`ISS-0135`) and LZ4/Zstd block + key-prefix compression (`ISS-0136`).
- **PostgreSQL-parity composite index pagination & serving:** per-column `DESC` ordering in ordered
  indexes for mixed-direction `ORDER BY ... LIMIT` pushdown (`ISS-0134`, closing the 3.7×
  `catalog_filter` gap), `MIN`/`MAX` from index ends and zone maps (`ISS-0074`, closing the
  5–280× gap), `IN` on ordered indexes (`ISS-0097`), and pgwire `IN`-list overhead (`ISS-0138`).
- **SQL & scan quick wins:** `ORDER BY` aggregate expressions (`ISS-0137`), CTE outer-filter
  pushdown (`ISS-0121`), coalesced cold column reads (`ISS-0083`), row-primary key-range reads
  (`ISS-0113`), and updated row-table cost constants (`ISS-0103`).

Exit criteria and a measurement protocol (including GCE `c3-standard-4-lssd` verification) are
finalized with the user before activating this milestone.
