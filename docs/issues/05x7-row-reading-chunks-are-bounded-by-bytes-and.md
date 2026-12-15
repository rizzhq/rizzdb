---
id: ISS-05x7
title: "Row-reading chunks are bounded by bytes and charged to the query budget as they are read"
status: in-progress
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

## Progress

- Row-tree chunk reads (`walk_rows`, the filtered row scan) end at 4 MiB of decoded rows and poll
  cancellation per MiB; id-list fetches (`update_batch_with`, the DML `get_many` loops) size their
  chunks from the rows already read (about 4 MiB each).
- Measured with the audit reproducer (1,024 rows × 3 MB, 64 MB pool, release server): the `LIKE`
  scan, `UPDATE` (with and without `WHERE`, `RETURNING`), `DELETE ... RETURNING` and plain
  `DELETE` now peak at 44–197 MB (before: ~3 GB).
- Still ~3 GB: `SELECT count(*), sum(length(v)) FROM fat`, `DELETE FROM fat WHERE id > 0`, and
  `INSERT INTO fat2 SELECT ...` / `INSERT ... SELECT ... ON CONFLICT` (the pool error fires only
  after the whole input is held). These materialize their input in the query layer before
  charging it; next step is to find and stream those paths.

