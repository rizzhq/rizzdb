---
id: ISS-05x7
title: "Row-reading chunks are bounded by bytes and charged to the query budget as they are read"
status: done
priority: P0
milestone: MS-0032
depends: []
created: 2026-12-15
adrs: [ADR-0067]
closed: 2026-12-15
---

# ISS-05x7 — Row-reading chunks are bounded by bytes and charged to the query budget as they are read

## Goal

Audit D4-F1/F2. Row-reading chunks (`WORK_BOUND` 1,024 rows, DML `update_batch_with` 2,048)
are bounded by row count only and charged to the query budget after they are materialized:
with 6 MB rows one `SELECT`, `UPDATE` or `DELETE` peaks at ~6 GB under a 64 MB pool, and the
statement timeout fires 5 s late. When it closes, every row-reading chunk is also bounded by
bytes and charged per row as it is read, so the pool and the deadline hold for wide rows.

## Outcome

Every row-reading chunk is now bounded by bytes as well as by rows (about 4 MiB), so wide rows
cannot turn a row bound into gigabytes:

- **Row-tree reads** (`walk_rows`, the filtered row scan) end a chunk at 4 MiB of decoded rows
  and poll cancellation every MiB.
- **Columnar scans** (`LsmColumnScan`, over entries runs, memtables and groups' merge winners)
  end a chunk at 4 MiB of values; the text dictionary a row scan keeps across chunks is
  materialized once it holds 1 MiB of strings, so it no longer keeps every distinct wide value.
- **Batch streams** (`BatchStream`) hand over a batch at about 4 MiB of values, whatever
  `stream_batch_rows` allows, and split a moved-through chunk the same way.
- **Id-list fetches** (`update_batch_with`, `delete_batch`, the DML `get_many` loops) size each
  chunk from the rows already read: 16 ids first, then about 4 MiB of rows.

Measured with the audit reproducer (`docs/reviews/2026-12-15-claude/repro_dml_fat_rows.py`,
1,024 rows × 3 MB, 64 MB pool, release server), peak RSS per statement:

| Statement | Before | After |
|---|---|---|
| `SELECT count(*), sum(length(v)) FROM fat` | 3,062 MB, 16 s | 146 MB, 2.1 s |
| `SELECT id FROM fat WHERE v LIKE '%z%'` | ~3 GB | 140 MB |
| `DELETE FROM fat WHERE id > 0` | 3,094 MB | 239 MB |
| `DELETE FROM fat RETURNING id` | ~3 GB | 196 MB (pool error) |
| `UPDATE fat SET v = v \|\| 'y'` (with and without `WHERE`) | ~3 GB | 62–190 MB (transaction-size error) |
| `UPDATE fat SET v = 'small' RETURNING id`, `DELETE FROM fat` | ~3 GB | 44–48 MB |
| `INSERT INTO fat2 SELECT ...` (and `ON CONFLICT`) | 3,061 MB, then pool error | 171 MB, pool error |

`INSERT ... SELECT` of 3 GB still fails with the pool error: its write set must hold the rows,
which the 64 MB pool rightly refuses; it now fails after 0.09 s instead of after reading the
whole input. Regression test `read_bounds::wide_row_streams_hand_over_byte_bounded_batches`
(fails without the fix: 24 rows of 1 MiB in one 25 MB batch). ADR-0067 amended.
