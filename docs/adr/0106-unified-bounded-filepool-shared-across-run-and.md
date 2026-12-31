# ADR-0106 — Unified bounded FilePool shared across .run and .seg files

- **Status:** accepted
- **Created:** 2026-12-23
- **Amends:** [ADR-0043](0043-bounded-open-run-files.md), [ADR-0080](0080-explicit-query-context-one-memory-reservation.md), [ADR-0081](0081-large-transactions-are-wal-chunks-with-a-commit.md), [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md), [ADR-0089](0089-out-of-row-blob-storage-for-large-values.md)
- **Amended by:** [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)
- **Related:** [ADR-0036](0036-manifest-edit-log.md)

## Context

`RunFiles` ([ADR-0043](0043-bounded-open-run-files.md)) previously bounded open `.run` file descriptors using a single `Mutex`
over a `HashMap` with an $O(N)$ linear scan on every eviction, and did not deduplicate concurrent
reopens of an evicted file. Meanwhile, derived-index segment readers (`BitmapSegmentReader`,
`JsonBitmapSegmentReader`, and `FtsSegmentReader`, [ADR-0083](0083-derived-indexes-are-manifest-registered-segments.md)) each held an owned
`Option<Box<dyn VfsReadFile>>` directly, leaving `.seg` OS file descriptors completely unbounded
across tables and indexes.

A single engine-wide sharded file cache bounds open handles across all immutable
table/blob/segment files
while keeping compact reader metadata resident and performing singleflight reopen outside locks.

## Decision

1. **Unified `FilePool` in `rizzdb-log`**:
   - Keyed by `(FileId, FileKind)` so `.run` and `.seg` (and future immutable files) share one
     global FD budget (`capacity`).
   - Sharded into `min(capacity, 16)` shards with shard capacities summing strictly to `capacity`,
     ensuring total cached open handles never exceed `capacity` even at tiny test caps (`1..=4`).
   - Each shard maintains an intrusive doubly-linked list over a `Vec<Node>` + `HashMap` for
     exact $O(1)$ lookup, MRU promotion, LRU eviction, and removal, dropping evicted
     `Arc<dyn VfsReadFile>` handles outside the shard mutex.
   - Concurrent misses on the same `(FileId, FileKind)` coalesce via per-shard singleflight
     waiters (`Mutex<InflightState>` + `Condvar`) with an RAII drop guard on the leader so I/O
     runs outside the shard lock and panics/errors never deadlock followers.
   - Reopened files are validated against their manifest-recorded length (`expected_len`) before
     insertion into the pool.

2. **Shared wiring across `.run` and `.seg`**:
   - `rizzdb_lsm::RunFiles` wraps `Arc<FilePool>` and exposes `RunFiles::pool() -> &Arc<FilePool>`.
   - `rizzdb_index::segment::cache::SegmentCache` adds `fn file_pool(&self) -> Option<Arc<FilePool>>`
     (default `None`); `BlockCacheAdapter` in `rizzdb-txn` returns `Some(lsm_env.files.pool().clone())`.
   - `BitmapSegmentReader`, `JsonBitmapSegmentReader`, and `FtsSegmentReader` use a shared
     `SegmentFile` abstraction (`Pooled { pool, id, len }` when `cache.file_pool()` is `Some`,
     falling back to `Owned` for standalone unit tests), keeping `SegmentMeta` resident in memory
     and calling `pool.forget(id, FileKind::IndexSegment)` in `Drop` before queuing deferred
     retirement ([ADR-0036](0036-manifest-edit-log.md)).

## Consequences

- Total open OS handles across all `.run` and `.seg` files stay strictly bounded by `capacity`
  (plus reads actively in flight), eliminating `EMFILE` risk under many derived indexes.
- Eviction drops from $O(N)$ under one global lock to $O(1)$ per shard with singleflight reopen.
- `rizzdb-index` stays decoupled from `rizzdb-lsm` (both depend only on `rizzdb-log::FilePool`).

## Amendments

### 2026-12-26

Extended `FilePool` to cover `.blb` out-of-row blob files and transaction/query spill files
(`txn-spill-*.tmp`, `query-spill-*.tmp`) under the same engine-wide FD cap (`capacity`):

- Generalized `FilePool` keys to `Typed { id, kind } | Named(Arc<str>)` and added
  `get_unverified_len(id, kind)` (for `.blb` reads whose `BlobRef` carries record offsets rather
  than total file length), `get_named(name)`, and `forget_named(name)`.
- `VfsBlobReader` (`rizzdb-log`) now reads through `Arc<FilePool>` (`VfsBlobReader::with_pool`
  sharing `RunFiles::pool()`); blob GC (`gc_blobs`), staged-blob rollback/drop (`StagedBlobs`),
  and aborted bulk loads (`BulkFileGuard`) all call `pool.forget(id, FileKind::Blob)` before file
  removal/retirement.
- `rizzdb-txn` spill readers (`SpillRun`, `SpillRunCursor`, `KeySpillRun`, `KeySpillCursor`,
  `MergedWriteIter`, `IdSpillBuffer`, `RowSpillBuffer`, `SpillFile`, `SpillReader`) acquire short-
  lived `Arc<dyn VfsReadFile>` handles via `pool.get_named` per block/frame instead of holding raw
  owned `Box<dyn VfsReadFile>` handles open, and call `pool.forget_named` before every `vfs.remove`.

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Ratchets `direct_vfs_handles` per subsystem in `cargo xtask health --check` to prevent raw `vfs.open_read()` bypasses outside `FilePool`.
