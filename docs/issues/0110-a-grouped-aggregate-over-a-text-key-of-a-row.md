---
id: ISS-0110
title: "A grouped aggregate over a text key of a row-primary table takes twice the table's scan"
status: planned
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0109
created: 2026-12-05
---

# ISS-0110 — A grouped aggregate over a text key of a row-primary table takes twice the table's scan

## Goal

- `SELECT tag, COUNT(*) FROM facts GROUP BY tag` (1000 texts) over 1M rows of a row-primary
  table takes 737 ms and `GROUP BY grp, status` with `MIN` and `MAX` 750 ms, where the
  table's scan with a sum of one column takes about 340 ms (the session, 2026-12-05, after
  ISS-0102 and ISS-0109); the column-primary table takes 34 ms and 33 ms, SQLite 446 ms.
  Not profiled: a row-primary scan gives a text column as one string per row (no
  dictionary), so every row's key is allocated, hashed and compared as a string.
- The class: `GROUP BY`, `DISTINCT` and joins on a text column of a row-primary table.
- When closed: the statement is profiled; then the scan's text values of a block are shared
  or coded (a dictionary per batch) if that is the cost, or the issue records what is.
