---
id: ISS-0063
title: "The demo serves the engine's read-ahead hints with parallel reads"
status: in-progress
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
  handle's `will_need` queues the range to 16 threads that read it and drop the bytes (a full
  queue passes the hint to the inner file). Reads return the same bytes.
- The demo opens its database through it.
- The engine hints 32 groups ahead (was 8) in a column scan and a fetch's column gather, so
  enough ranges are queued to keep such a disk's reads in flight.

## Tests

- `readahead::tests::hints_are_read_by_the_threads_and_reads_are_unchanged`: queued hints are
  read by the threads (also one past the end), reads return the written bytes.
- `readahead::tests::a_database_opens_and_answers_through_it`: create, write, checkpoint, close,
  reopen and query through the wrapper.
