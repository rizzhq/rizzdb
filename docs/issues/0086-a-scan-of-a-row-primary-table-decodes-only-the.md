---
id: ISS-0086
title: "A scan of a row-primary table decodes only the columns it reads"
status: in-progress
priority: P1
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0086 — A scan of a row-primary table decodes only the columns it reads

## Goal

- A scan of a row-primary table (the default storage) decodes each full row into values and
  builds the batch from them: every scan query of the [engine comparison](../experiments/engine-comparison.md) takes 2.5–3.3 s for 1M rows of
  16 columns whatever it reads (about 2.6 µs a row), 100–1000 times the column-primary table
  and 3–80 times SQLite, which is also a row store and decodes only the columns a statement
  reads (`refs/sqlite/src/vdbeaux.c`, `sqlite3VdbeSerialGet`). The process peaks at 230 MiB
  against 43 MiB.
- The class: any aggregate, filter or join over a row-primary table that no index answers.
- When closed: a row scan decodes only the projected columns of each row and tests pushed
  predicates before it builds values (the row format gives a column's position without
  decoding the columns before it, or the issue records why it cannot and what changes);
  tests on tables of few and many columns, with nulls and with text of every length; the
  comparison's scan class measured before and after.
- Related decision, the user's: which storage a table gets by default (ADR-0015); see gap 1
  of the comparison.

## Behavior

- A full scan of a row-primary LSM table is planned as the table-columns scan
  (`Scan::TableColumns`), as a column-primary table's is: the storage reads the stored
  rows through its columnar cursor, which decodes only the columns the statement reads,
  tests pushed ranges before it builds values, and hands batches of columns over. The
  executor's row scan (`Scan::RowFull`) stays for the reference storage.
- A batch stream returns its first batches early: the first is returned once it holds 64
  rows, each next one at four times as many, up to `stream_batch_rows`. A statement that
  needs few rows (`LIMIT`, `EXISTS`) over a filter few rows pass no longer waits for a
  full batch of passing rows; this holds for both storages.
- Results do not change; `EXPLAIN` of a row-primary table's full scan shows the
  table-columns scan with its pushdown.
- Not in this issue: a row format with column offsets (a column is reached by walking
  the values before it), the eager decode of row blocks into the cache.

## Tests

- The existing differentials and the storage matrix (default row-primary, `RIZZDB_STORAGE=
  column`, `RIZZDB_LSM_TINY=1`) run every query on the new plan; plan goldens for a
  row-primary full scan with one and two pushed columns and a residual.
- The stream: batch sizes grow 64, 256, 1 024, ... to the limit; a filtered stream's first
  batch is returned after the chunks that give 64 rows, not 8 192; rows and order equal
  the whole scan's.
- The comparison's scan class on the row-primary table before and after, with peak memory,
  and `LIMIT 10` over a filter on both storages.
