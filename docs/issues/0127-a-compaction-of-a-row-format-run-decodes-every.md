---
id: ISS-0127
title: "A compaction of a row-format run decodes every row into values and encodes it again"
status: done
closed: 2026-12-06
priority: P2
milestone: MS-0008
depends: []
split-from: ISS-0123
created: 2026-12-06
---

# ISS-0127 — A compaction of a row-format run decodes every row into values and encodes it again

## Goal

- A compaction (and a flush) of a row-primary table's row tree decodes each put into a
  `Row` (an allocation for the values, one for each text) and encodes it into a new buffer
  that grows value by value. Samples of the compaction after a load of 1M rows (ISS-0123's
  profile): 38 of 53 in the writer's `push_value`, 27 of them growing the buffer, 12 in
  the cursor's decode. The codec is canonical (a decode refuses any other form), so the
  bytes written are the bytes read.
- The class: every compaction and flush of a table stored by rows, which is the default:
  the background cost of any write load, and the time of `compact_table` after a load.
- When closed: a compaction of a run of entries copies a put's stored bytes after the
  checks a decode makes, building no row; an encode reserves the row's length once.

## Behavior

- No change of any file's bytes, of what a compaction keeps or drops, or of what it
  refuses: a value that a decode would refuse (a tag, a length, a non-canonical float, text
  that is not UTF-8, JSON that is not normalized, trailing bytes) fails the compaction with
  the same `StorageCorrupted`, when the cursor moves onto the value (before: when it loaded
  the value's block); the value is never copied.
- A compaction's and a GC rewrite's cursor reads a run of entries through the block cache
  as before (the same reads in the same order); a block it reads is kept with its puts'
  bytes and not counted as decoded values, a block a scan had decoded is copied by its
  values as before.
- The copy applies when the output is a run of entries and no column is being removed
  (data removal reads the row to null the slots); otherwise as before.

## Tests

- Codec: `check_row` accepts exactly what `get_row` accepts, over random rows of every
  type and over each of them with one byte changed or cut.
- LSM: an isolated cursor (a compaction's input) hands out, for each put, stored bytes
  equal to the encoding of the row it decodes to; a put whose text is not UTF-8, whose
  Bool is not 0 or 1 or that has trailing bytes, under a valid CRC, fails the move onto it
  with the scan cursor's `StorageCorrupted`, and the cursor shows no entry.
- The existing compaction, GC and differential tests (data other than the load's).

## Outcome

- Delivered: `codec::check_row` (the checks of `get_row`, building nothing); an isolated
  cursor (a compaction's and a GC rewrite's input) over a run of entries of a row tree keeps
  a block's puts as bytes, checks each when it moves onto it, and the compaction pushes the
  bytes into an output of entries; `encode_row_value` reserves the row's length. The
  sqlbench load reports its phases (`phases_s`).
- Differs from the first draft: the cursor reads through the block cache as before, not
  outside it. Reading outside changed the order of file operations, and the crash loops'
  pinned seeds lost their coverage (4 tests); with the cache the operations are the same
  and the seeds stay. A block that a scan has decoded and left in the cache is copied by
  its values as before.
- Measured, the development session, files in memory (`/dev/shm`), the comparison's load of
  1M + 100k + 1000 rows on row-primary tables, the `compact_table` phase of the large
  table, s: without indexes 2.3 → 0.74 (two runs: 0.73, 0.75); with the three index builds
  running beside it 6.2 → 1.3–1.9 (their scans leave decoded blocks in the cache). The
  whole load: 12.8 → 9.0 without indexes, 18.0–20.4 → 13.2–13.8 with them. Column-primary
  tables are not touched (4.3–4.5 s for the phase: their groups are regrouped).
- ISS-0123's profile, for its decision: of the load's time the inserts are about 8–10 s,
  the compaction now under 2 s, the index builds 3.4 s (row) and 8.8 s (column): ISS-0128.
- Gates: fmt, both clippy forms, check-disallowed, records check; the full checks: nextest
  (all passed, the crash loops included), doc tests, the differentials in release, release
  clippy, rustdoc with all features, the column-primary run; the tiny-LSM run fails only
  `compact_table_rewrites_flushed_runs_into_larger_row_groups` (ISS-0080). Not run: loom, `check-bench-plain.py`, the per-crate checks,
  rustdoc without features.

