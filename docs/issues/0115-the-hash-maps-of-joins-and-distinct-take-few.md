---
id: ISS-0115
title: "The hash maps of joins and DISTINCT take few distinct bits from texts that differ in their last bytes"
status: planned
priority: P3
milestone: MS-0008
depends: []
split-from: ISS-0084
created: 2026-12-05
---

# ISS-0115 — The hash maps of joins and DISTINCT take few distinct bits from texts that differ in their last bytes

## Goal

- Found in ISS-0084: `FxHasher` multiplies a word at a time, so each bit of its state
  depends only on the input bits below it. Keys that differ only in the high bits of a word
  (texts of 5 to 8 bytes by their last bytes, integers by high bits) differ in few bits of
  the state: 10 000 keys of 1000 texts `tag-0000`… and a small integer had 1024 distinct
  values in the 32 bits the table of groups took its tag from. The table of groups now
  folds the state (ISS-0084); the hash maps of joins, `DISTINCT` and the per-batch grouping
  (`FxMap`, the standard table: bucket from the low bits, a 7-bit tag from the top ones)
  still take `rotate_left(26)` of the state. Folding there too cost a join by sequential
  integer keys 10 % (36.5 to 40.6 ms), so it was not done blind.
- When closed: a join and a `DISTINCT` by such text keys are measured against the same
  statements by well-spread keys; if they are slower, the hash of texts is mixed where a
  text is hashed (once a dictionary code where the column holds codes) without the cost to
  integer keys, with a test of the spread; if not, the issue records the figures.
