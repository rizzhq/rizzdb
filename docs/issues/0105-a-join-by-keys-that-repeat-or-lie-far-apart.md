---
id: ISS-0105
title: "A join by keys that repeat or lie far apart probes a hash table of row lists"
status: planned
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0094
created: 2026-12-05
---

# ISS-0105 — A join by keys that repeat or lie far apart probes a hash table of row lists

## Goal

- An inner join by one integer key whose build keys are unique and close together (a table
  joined by its key) reads one slot of a dense array a row (ISS-0094: join of 1M rows to 1000
  rows 29 → 15 ms). Every other join still probes `HashMap<i64, Vec<usize>>` (one list per
  key on the heap) or a map of `Vec<Value>` keys, builds a `Vec<Option<usize>>` of build rows
  and gathers the probe columns row by row: about 85 instructions a probe row in the profile.
- When closed: build keys that repeat or lie far apart are probed without a list per key
  (rows chained in one array), LEFT, SEMI and ANTI joins use the typed probe, and a join of
  two or more keys of fixed width hashes them without a `Value` per key. The issue records
  the engine comparison's joins and one join by a non-unique key before and after.
