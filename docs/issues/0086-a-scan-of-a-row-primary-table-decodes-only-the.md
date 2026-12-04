---
id: ISS-0086
title: "A scan of a row-primary table decodes only the columns it reads"
status: planned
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
