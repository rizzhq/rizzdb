---
id: ISS-0063
title: "The demo serves the engine's read-ahead hints with parallel reads"
status: done
closed: 2026-12-04
priority: P1
milestone: MS-0006
depends: []
split-from: ISS-0062
created: 2026-12-04
---

# ISS-0063 — The demo serves the engine's read-ahead hints with parallel reads

## Goal

- E2 (first request of a fresh instance ≤ 300 ms) is still missed deployed after ISS-0062
  (bc3af7e): stats preset 315 ms, laptops preset 362 ms, search by price 379 ms. The engine
  now hints the ranges a scan or fetch reads next, but `posix_fadvise(WILLNEED)` gives little
  concurrency on the Cloud Run gen2 disk: the stats preset still spends 160-237 ms in ~800
  serialized file reads.
- When closed: the demo binary acts on the hints itself, with reads on threads of its own, so
  several reads are in flight; the engine is unchanged apart from letting an embedder open a
  database over its own file system.

## Behavior

- `rizzdb::vfs` re-exports the file system traits (`Vfs`, `VfsReadFile`, `StdVfs`, ...);
  `Database::open_with_vfs` and `Database::create_with_vfs` open or create a database over a
  given `Vfs`.
- The demo's `readahead::ReadAheadVfs` wraps `StdVfs`: every call delegates, and a read
  handle's `will_need` queues the range to 8 threads that read it and drop the bytes (a full
  queue passes the hint to the inner file). Reads return the same bytes.
- The demo opens its database through it.

## Tests

- `readahead::tests::hints_are_read_by_the_threads_and_reads_are_unchanged`: queued hints are
  read by the threads (also one past the end), reads return the written bytes.
- `readahead::tests::a_database_opens_and_answers_through_it`: create, write, checkpoint, close,
  reopen and query through the wrapper.

## Outcome

Delivered as specified (8 groups of hints, 8 threads). Deployed E2, medians of 3 (engine ms):

| build | stats preset | Laptops preset | search price desc | search page 3 |
| --- | --- | --- | --- | --- |
| bc3af7e, hints only | 315 | 362 | 379 | 252 |
| 655143a, read-ahead threads | 296 | 313 | 254 | 241 |
| 15dfe26, 32 groups ahead, 16 threads | 347 | 316 | 279 | 203 |
| 4d3ca75, back to 8 and 8 (+ ISS-0064) | 292 | 335 | 293 | 212 |

A deeper window (15dfe26) was slower for the scan (`file_read` of the stats preset 253-300
against 203-416 ms) and was reverted. The spread between fresh instances of one build is as
large as the gains (the stats preset's 826 reads: 109-307 ms in one run), so the read-ahead's
effect is within the noise for the scans and positive for the descending search.
