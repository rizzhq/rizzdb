---
id: ISS-05x7
title: "Row-reading chunks are bounded by bytes and charged to the query budget as they are read"
status: planned
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
---

# ISS-05x7 — Row-reading chunks are bounded by bytes and charged to the query budget as they are read

## Goal

Audit D4-F1/F2. Row-reading chunks (`WORK_BOUND` 1,024 rows, DML `update_batch_with` 2,048)
are bounded by row count only and charged to the query budget after they are materialized:
with 6 MB rows one `SELECT`, `UPDATE` or `DELETE` peaks at ~6 GB under a 64 MB pool, and the
statement timeout fires 5 s late. When it closes, every row-reading chunk is also bounded by
bytes and charged per row as it is read, so the pool and the deadline hold for wide rows.
