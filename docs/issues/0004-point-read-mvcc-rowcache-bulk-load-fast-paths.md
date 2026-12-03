---
id: ISS-0004
title: "Point-read, MVCC `RowCache` & bulk-load fast paths"
status: done
depends: []
---

# ISS-0004 — Point-read, MVCC `RowCache` & bulk-load fast paths

## Outcome

O(1) intrusive `BlockCache` + 16-shard MVCC `RowCache`, zero-alloc memtable/key-log point &
bounded-range cursors, `[min_key, max_key]` bulk-load PK uniqueness short-circuits,
direct-to-`ResultBatch` `PreparedSql` PK fast paths (in-txn point read 0.6 µs; prepared SQL
point read 1.5 µs — 1.58× faster than SQLite; async mixed OLTP 7.2× faster than SQLite; bulk
load 134–184k rows/s).

## Specs

Phases [36](../archive/phases/phase-36-oltp-read-path-and-prepared-statements.md)–[40](../archive/phases/phase-40-reader-range-scan-and-batched-cache.md), [42](../archive/phases/phase-42-zero-alloc-pk-reads-and-direct-batch.md), [43](../archive/phases/phase-43-bulk-load-pk-uniqueness-fast-path.md)
