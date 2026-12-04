---
id: ISS-0093
title: "A full row by key from a column-primary table decodes one value per chunk"
status: planned
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0085
created: 2026-12-04
---

# ISS-0093 — A full row by key from a column-primary table decodes one value per chunk

## Goal

- `SELECT *` by primary key from a column-primary table of 16 columns takes 1.64 ms warm
  (each repeat another key) against 0.042 ms from a row-primary table and 0.058 ms in SQLite
  ([engine comparison](../experiments/engine-comparison.md)); three columns by key take 0.010 ms. Each column's chunk is located, checked and
  decoded for one value.
- The class: full-row reads by key on column-primary tables; it weighs on which storage is
  the default (ISS-0086).
- When closed: a point read takes one value from a FOR or DICT chunk without unpacking the
  chunk, and the cost per column is measured (locate, check, decode) to say what remains;
  or the issue records why the layout cannot do better. Related: ISS-0082.
