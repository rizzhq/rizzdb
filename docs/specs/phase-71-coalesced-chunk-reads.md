# Phase 71 — A Fetch Reads a Group's Missing Chunks in One File Read (`#44`)

- **Status:** Closed (2026-12-03; fast tier, local checks only; `#44` stays in progress for
  its other items)
- **Roadmap item:** `#44` (its first item: one small file read per column chunk)
- **Goal:** After Phase 70 the first "Laptops by CPU/RAM" on the deployed demo (Cloud Run,
  1 vCPU / 512 MiB) spent 366 ms of 614 ms in 9,903 file reads of ~700 bytes each (~37 µs per
  read there, ~1.3 µs locally): a bulk read by a bitmap reads each projected column chunk of a
  group with its own read.

## Behavior

- **`RunHandle::chunks(g, cs)`** (used by the bulk fetch, `multi_point_read_columns`): the
  chunks of group `g` it needs are looked up in the block cache; when two or more miss and the
  byte span from the first missing chunk's start to the last one's end is at most
  `COALESCE_SPAN` (64 KiB), the span is read with one file read, each missing chunk is cut
  from it, fully checked (`Checked::Full`, ADR 0034 decision 5, as a cached chunk always is)
  and inserted into the cache. Otherwise each missing chunk is read on its own, as before.
- The span may include chunks of the group the fetch does not need (columns between the
  projected ones): they are read but neither checked nor cached. Bytes read grow (the Laptops
  query: 6.97 → 8.71 MB) for a third of the reads.
- A truncated span fails `G1`; a chunk in the span fails with its own rule, as when read alone.
- Scans, point reads and the per-key fetch are unchanged.

## Tests

- `colscan_tests::a_fetch_reads_a_groups_missing_chunks_in_one_file_read`: a fetch of two
  columns of a group reads them in one file read and answers as the per-key path; with one
  column cached the other is read alone; a planted G7 in a chunk of the span fails the fetch
  with G7.

## Outcome

- Local container, the 1M-product demo database, "Laptops by CPU/RAM" after a start: file
  reads 9,903 → 3,301, bytes 6.97 → 8.71 MB, time unchanged (~126–131 ms; local reads are
  cheap).
- The deployed demo (revision `e237267`, a new instance, engine time, one reading each),
  "Laptops by CPU/RAM" against Phase 70:

  | Reading | Before | After |
  | --- | --- | --- |
  | First after a start | 614 ms (`file_read` 366 ms, 9,903 reads) | 435 ms (`file_read` 217 ms, 3,301 reads) |
  | After other requests | 382 ms | 231 ms (6,496 misses in 3,248 reads, `file_read` 13 ms) |
  | Repeated | 139–171 ms | 125–152 ms |

  A read of a span costs ~66 µs there against ~37 µs for a single chunk: the time goes with
  the number of reads more than with their bytes. The first read is now mostly `bitmap_scan`
  (168 ms) and `file_read`.
