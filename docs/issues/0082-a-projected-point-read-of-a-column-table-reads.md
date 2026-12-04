---
id: ISS-0082
title: "A projected point read of a column table reads only its columns, not the whole row for the row cache"
status: planned
priority: P2
depends: []
split-from: ISS-0068
created: 2026-12-04
---

# ISS-0082 — A projected point read of a column table reads only its columns, not the whole row for the row cache

## Goal

- `get_by_key_projected` of an LSM table with the row cache enabled reads the whole row at
  the current snapshot, to fill the cache (`crates/rizzdb-txn/src/lsm/read.rs`). On a
  row-primary table the row is one block either way. On a column-primary table it is one
  chunk per column: a read of 3 of 23 columns makes 23 chunk reads, and since ISS-0068 those
  chunks lie in up to as many places of a cluster (hinted together, but all read).
- Figure (ISS-0068, the demo's products table, a cold instance): one row by key makes 24 file
  reads in 7 file regions, 38-50 ms as a first request.
- When closed: a projected point read of a column-primary table reads the chunks of the
  columns asked for; what the row cache then holds (nothing, or projected rows) is decided
  with a measurement of warm point reads on a table of each kind, not only the demo's.
