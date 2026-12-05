---
id: ISS-0113
title: "A key range of a row-primary table costs two tree reads a row"
status: planned
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0112
created: 2026-12-05
---

# ISS-0113 — A key range of a row-primary table costs two tree reads a row

## Goal

- A key range of a row-primary table walks the key tree (key to owner) and reads each
  owner's row from the row tree by a batched point read (`LsmAuthority::key_chunk`,
  `RunHandle::get_sorted`): two tree reads a row. Measured (2026-12-05, the comparison's 1M
  rows, the session, ms): `COUNT(*) WHERE id BETWEEN 100000 AND 110000` 2.2 (SQLite 0.25,
  DuckDB 0.68, a column-primary table 0.9 after ISS-0112); 2 000 rows with two text columns
  0.67 (SQLite 1.4).
- A profile of the count (120 samples): the key tree's walk 29, the point read 64 (the
  run's `get_sorted` 34 on its own: per key the range check, the Bloom probe, the search in
  the block; `memcmp` 20), the rows into a batch 5.
- The class: range reads by primary key on the default storage that return or count many
  short rows.
- When closed: profiled by instruction; the cheap steps taken where they pay (no Bloom
  probe for a key that falls in the block held, a count that needs no column reads no row),
  and the issue says what a table clustered by its key would give and cost (a decision of
  its own, not taken here).
