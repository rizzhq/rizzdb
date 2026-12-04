---
id: ISS-0098
title: "A point read of a row whose block is not in the cache costs about 30 us against SQLite's 2-4"
status: planned
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0091
created: 2026-12-04
---

# ISS-0098 — A point read of a row whose block is not in the cache costs about 30 us against SQLite's 2-4

## Goal

- With the files in memory, a row by primary key that the caches have not seen costs
  RizzDB 0.03-0.04 ms; ten such rows by an `IN` list 0.28 ms (row-primary) and 0.33 ms
  (column-primary, two columns) against SQLite's 0.035 ms for the ten (engine comparison,
  serving class, the session, 2026-12-04, each repeat other keys). A key read again costs
  0.004 ms. SQLite walks its B-tree to the cell and decodes it; where RizzDB's time goes
  (finding the run and group, checking and decoding the whole block or chunk, filling the
  block and row caches) is not measured.
- The class: serving reads of keys spread over a table larger than the caches.
- When closed: the read is profiled (the query profile, then `perf`) next to SQLite on the
  comparison's data and on a table of other shape, the issue records where the time goes,
  and the general costs are removed or filed. Related: ISS-0082, ISS-0093.
