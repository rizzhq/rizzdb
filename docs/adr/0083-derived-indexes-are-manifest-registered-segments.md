# ADR-0083 — Derived indexes are manifest-registered segments with signed deltas

- **Status:** accepted
- **Created:** 2026-12-15
- **Supersedes:** [ADR-0022](0022-persisted-representations.md)
- **Amends:** [ADR-0002](0002-logical-only-wal.md), [ADR-0003](0003-single-commit-sequencer.md), [ADR-0006](0006-snapshot-registry-and-gc-horizon.md), [ADR-0008](0008-bitmap-index-candidate-superset.md), [ADR-0012](0012-catalog-ddl-and-manifest.md), [ADR-0016](0016-synchronous-maintenance-and-non-blocking-reads.md), [ADR-0017](0017-conflict-table-and-two-horizons.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0019](0019-lock-hold-invariant.md), [ADR-0023](0023-group-commit-and-watermarks.md), [ADR-0024](0024-narrow-table-storage-traits.md), [ADR-0027](0027-partial-column-update-records.md), [ADR-0030](0030-online-index-build-and-representation-drops.md), [ADR-0031](0031-bitmap-dirty-only-on-change.md), [ADR-0032](0032-filtered-facet-counts-and-bitmap-selection.md), [ADR-0033](0033-multi-column-bitmap-indexes-and-bands.md), [ADR-0035](0035-resident-projections-retired.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0040](0040-online-backup.md), [ADR-0044](0044-a-facet-request-s-range-answered-by-a-banded.md), [ADR-0046](0046-persistent-full-text-indexes-and-lazy-disk.md), [ADR-0049](0049-json-dynamic-subcolumns-sql-path-expressions-and.md), [ADR-0052](0052-sql-full-text-search-predicates-and-bm25-ranking.md), [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md)
- **Amended by:** [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md), [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md)
- **Related:** [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md)

## Context

Bitmap, JSON path, and full-text indexes share one lifecycle of an in-memory delta and
immutable segments, and leaves one question to a prototype: a separate segment per index, or
an index section inside each data run. Today the bitmap index is fully resident, persisted as
one whole-snapshot file registered in the manifest ([ADR-0022](0022-persisted-representations.md)), with a per-row latest-value
table in the writer; full-text and JSON indexes are sidecar files outside the manifest that
are rebuilt after an unclean shutdown.

A segmented-bitmap prototype reading e-shop and `fts-probe` facet queries across 1 to 64
immutable pieces checked every answer against the resident index. Bench-host medians
(200 000 rows):

- One piece reads like the resident index (`fts-probe` facets: 66 vs 66–68 µs).
- Pieces that only list the rows they wrote, so that readers mask older pieces, cost per
  piece whatever their size: two pieces 1.2–3.8× of one, sixteen 2.4–18×, sixty-four 4–52×.
  This is all an index inside data runs can offer, and its piece count is the run count of
  the row tree (4 to 12 level-0 runs plus one per level).
- Deltas that name the rows that lost each value cost by their content: one delta holding 1 %
  of the rows costs 1.06–1.09× of one piece, one holding 25 % costs 1.14–1.33×.
- Merging pieces costs 0.1–34 ms; building one from 200 000 rows costs 20–80 ms, and an in-run
  index is built from rows at every compaction of its run.

## Decision

**Separate segments.** A derived index is a set of its own immutable segment files registered
in the manifest. No index data is stored in data runs; the run format does not change.

**Common lifecycle** (bitmap and facet, JSON path, full-text):

- An in-memory delta with a fixed byte cap receives prepared changes at publish.
- Flushing the delta writes a segment covering a commit-timestamp range. It is live once a
  synced manifest edit ([ADR-0036](0036-manifest-edit-log.md)) references it; the edit names the index, the range and the
  segments it replaces.
- Merging runs in maintenance beside compaction, by the index's own policy, independent of
  the row tree's shape.
- Recovery loads the segments the manifest names and replays the WAL above the newest
  segment's range into the delta. Nothing is rebuilt by a table scan.
- Backup, drop and retirement treat segments as they treat run files ([ADR-0040](0040-online-backup.md)).
- Segment blocks are read through the shared block cache; decoded bitmaps of hot values are
  cached, since decoding per query costs 1.6–2.9×.

**Bitmap segments.** One *base* segment holds value to row bitmap for every row up to its
timestamp. A *delta* segment and the in-memory delta hold, per value, the rows that gained it
and the rows that lost it. The lost value comes from the row's old image in commit
preparation, so the writer keeps no per-row latest-value table and segments keep no
written-row masks. A row whose value did not change is in neither set.

**Merge policy.** At most one base and a bounded number of delta segments per index (first
bound: 4). Deltas merge among themselves; when they hold more than a fixed share of the
base's rows (first value: 2 %), they merge into a new base.

**Snapshots.** The rule of [ADR-0008](0008-bitmap-index-candidate-superset.md) stays: the index answers exactly for rows outside the
dirty set and rechecks dirty rows against the row version at the reader's snapshot. The
dirty set covers changes above the version horizon and lives in the delta and in each
segment's footer; a merge drops rows settled below the horizon.

## Alternatives considered

- **Index section inside each data run:** readers must mask across every run (2.4–52× at 16–64
  pieces), a run cannot name lost values without reading older runs, the index is rebuilt
  from rows at every compaction, and the run format changes for every index family.
- **Segments with written-row masks instead of signed deltas:** no need for the old image, but
  even a 1 % second piece costs 1.2–1.6×.
- **Keep the resident whole-snapshot file:** memory proportional to the index and a full
  rewrite per persist; the reason to move derived indexes to immutable segments.

## Consequences

- Segmented derived indexes depend on transaction-prepared index deltas for the old image.
- Its facet criterion (within 10 % of the baseline) holds in the prototype only while deltas
  hold about 1 % of the rows (1.06–1.09×). The merge thresholds above are set for that and must
  be measured again with the real delta and snapshot recheck, which the prototype lacks.
- JSON path segments use the bitmap format keyed by path and value. Full-text segments use the
  same lifecycle; each family defines its own binary segment codec.
- The prototype's e-shop evaluator is 3.5× slower than the engine's on one piece. That is the
  evaluator, not the format, so the engine must keep its fast evaluator when moving it
  onto segments.

## Amendments

### 2026-12-18

Concrete storage, cache, and concurrency contracts adopted across all derived-index segment families:

- **Manifest & file registration (`rizzdb-log`):** `FileKind::IndexSegment` (`<id:020>.seg`,
  8-byte magic `RZSEG\0\0\x01`, fixed 48-byte `RZSF` CRC-32C footer), manifest record
  `KIND_INDEX_SEGMENTS = 6` (`ManifestV2::index_segments: BTreeMap<IndexId, IndexSegmentsEntry>`),
  and edit `OP_INDEX_SEGMENTS = 6` (`Set`, `Flush`, `Merge`, `RaiseReplayFrom`, `Remove`).
  `IndexSegmentFamily` distinguishes `Bitmap`, `JsonBitmap`, and `Fulltext`. All registered `.seg`
  files participate in `ManifestV2::files()`, `min_replay_from()`, online backup, orphan cleanup,
  and file retirement identically to LSM runs.
- **Shared block cache (`rizzdb-lsm`):** `BlockCache` stores opaque `Arc<dyn Any + Send + Sync>`
  custom entries (`get_custom_any` / `insert_custom_any`) billed against the single
  `MemoryManager`-governed LRU cache.
- **Lock hierarchy & deferred retirement (`rizzdb-txn`, `rizzdb-index`):** Per-index I/O
  serialization (`io_lock`, acquired in ascending `IndexId` order) sits above `manifest`, which
  sits above leaf per-index `state`; `CommitSection` acquires only leaf `state`. Replaced `.seg`
  files are retired via `defer_retire(RetireQueue)` on `BitmapSegmentReader`, closing the file
  handle in `Drop` before queuing deletion ([ADR-0036](0036-manifest-edit-log.md)) so active snapshots remain readable.
- **LSM GC coordination:** `cap_gc_horizon` caps LSM GC at `min(replay_from)` across all live
  segmented indexes, and maintenance unblocks stalled GC horizons by flushing or emitting
  `RaiseReplayFrom`.

### 2026-12-18

Full-text segment layout and query/lifecycle contracts (`IndexSegmentFamily::Fulltext = 2`):

- **64-bit row identity & segment layout (`rizzdb-index`):** Every posting, position list,
  document-length block, deleted-doc bitmap, and dirty-row set uses full 64-bit `RowId`
  (`PostingList64`, `PositionList64`, `Roaring64`). Segments reuse `FileKind::IndexSegment`
  (`RZSEG\0\0\x01` header + 48-byte `RZSF` CRC-32C footer) with 128-term front-coded CRC-32C
  dictionary blocks, 1024-bit per-block Bloom filters, lazy per-term posting/position blobs, and
  chunked `DocLenBlock::{Dense,Sparse}` blocks carrying 128-doc `sub_min_dl` bounds for exact
  64-bit Block-Max WAND. All decoded blocks share `SegmentCache` (`BlockCache`).
- **Signed multi-layer evaluation & BM25 statistics:** Queries read a wait-free `FtsSnapshot`
  combining `base + deltas + frozen + active`. Corpus `doc_count` and `total_doc_len` are summed
  across layers (`i64` signed deltas in delta segments/memtables); newer layers mask older layers
  via `written_docs` / `deleted` bitmaps so BM25 scoring, 2× title boost, prefix (`0.75×`), typo
  (`0.55×`), and phrase queries match single-layer semantics bit-for-bit.
- **No size cap and no silent table-scan fallback:** The legacy 1 GiB `.fts` file cap and
  `scan_fallback` table-scan mode are removed. Initial base builds and streaming k-way segment
  merges spill/stream without holding the corpus in memory; dropped or unavailable indexes return
  `Error::NotCovered` instead of silently scanning the base table.

### 2026-12-18

Deleted the legacy resident bitmap index writer, whole-snapshot `.idx` persistence, synchronous
handover (`SyncReps`), and `.fts`/`.jbm` sidecar lifecycle across `rizzdb-index` and `rizzdb-txn`:

- **Single derived-index lifecycle:** All three derived index families (`Bitmap`, `JsonBitmap`,
  `Fulltext`) exist solely as manifest-registered `.seg` files and bounded in-memory signed deltas.
  Unclean-shutdown recovery loads `.seg` metadata from the manifest and replays WAL from each
  index's `replay_from` without full table-scan rebuilds.
- **Maintenance & retirement invariants:** Background segment maintenance (`unblock_gc_horizon`,
  `flush_oldest_frozen`, `merge_if_needed`) acquires per-index `io_lock` non-blockingly via
  `try_lock_io()`, yielding immediately if a checkpoint or `CREATE INDEX` holds `io_lock`.
  Checkpoints always drain `RetireQueue` via `manifest.cleanup()` even on the no-op fast path so
  files retired after a concurrent drop + reader release are reclaimed promptly.

### 2026-12-25

Bitmap segment metadata advances to `FORMAT_VERSION = 2` (backwards-compatible: readers still open
v1 segments with empty `level_trees`), adding optional hierarchical roaring-bitmap level-trees
(`LEVEL_FANOUT = 4` hierarchical facet-group tree) over `add_blocks` of durable
base segments:

- **Streaming bottom-up build (`O(log N)` RAM):** While writing a durable base segment's sorted
  `Polarity::Add` stream, `BitmapSegmentWriter` aggregates leaf-block unions bottom-up (`fanout = 4`)
  into CRC-32C-checked summary blocks written inline in the `.seg` data section and indexed by
  per-level `LevelNodeEntry` directories in segment metadata. Delta segments and temporary bulk
  spill runs omit level trees (`level_trees` empty), keeping write amplification bounded to
  compaction/base builds.
- **Lazy cached `O(log N)` range unions:** `BitmapSegmentReader::range_union` handles at most 2
  partial edge leaf blocks at Level 0 and covers all interior blocks top-down via `level_trees`
  through the shared `BlockCache`, always excluding `Value::Null` (which sorts first in
  `Value::Ord`). `range_cardinality_upper_bound` answers planner estimates in `O(log K)` from
  metadata with zero block I/O.
- **First-class range conditions (`FacetSelect::range`):** `FacetSelect` carries an optional
  `(Bound<Value>, Bound<Value>)` range evaluated via `BitmapSnapshot::range_candidates` (exact
  chronological signed-delta composition across `base + deltas + frozen + active` plus
  `dirty_after`), removing the legacy 256-value discrete range cap in `bitmap_conds` and routing
  contiguous `BANDS(...)` interior spans through the level tree.

### 2026-12-25

All derived-index segment families (`Bitmap`, `JsonBitmap`, `Fulltext`, and future segment families)
now share one container framing module (`rizzdb_index::segment::container`) and one metered,
validated 64-bit `Candidates` Roaring codec:

- **Single `.seg` container authority (`container.rs`):** `SegWriter` (64 KiB fixed array buffer),
  `open_segment` (the sole `vfs.open_read` entry point in `rizzdb-index`, verifying header magic,
  48-byte `RZSF` footer + manifest `footer_crc`, metadata CRC, and `FilePool` registration),
  `read_crc_block`, and shared `key_block` / `dirty_by_ts` codecs replace the three divergent copies
  across `bitmap.rs`, `json_bitmap.rs`, and `fulltext/{mod,format}.rs`.
- **Single validated, metered Roaring decode ([ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)):** The unmetered
  `validate_and_deserialize_roaring` helper and `Candidates::set_chunk_bytes` are deleted. Both
  fixed-width (`get_candidates`) and varint (`decode_candidates_varint`) segment decoders route
  through `decode_validated_roaring_chunk` (`validate_and_deserialize_roaring_metered` charged to
  `MemoryClass::Query`), enforcing strictly ascending `hi` chunk keys, non-empty chunks, and
  `chunk.max() < 2^16` uniformly across all segment families.
- **Metered `SegmentCache` and `JsonBitmapSnapshot` evaluators:** `SegmentCache::memory()` exposes
  the engine `Arc<MemoryManager>` for transient segment decoding, and `JsonBitmapSnapshot::match_values`,
  `match_range`, and `clean_path_counts` enforce `&dyn Resources` (`check_cancel()` and RAII
  `Reservation` accounting) throughout overlay and block scans.

### 2026-12-23 — [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md)

Replaces owned `VfsReadFile` handles on `.seg` segment readers with pooled `SegmentFile::Pooled` reads through `FilePool`.

### 2026-12-23 — [ADR-0107](0107-unified-segmentedindexstore-and-retryable.md)

Consolidates per-family `.seg` store orchestration (`Bitmap`, `JsonBitmap`, `Fulltext`) into generic `SegmentedIndexStore<F: SegmentFamily>`.

### 2026-12-27 — [ADR-0116](0116-zerocopy-binary-layouts-and-panic-free-trust.md)

Decodes `.seg` headers (`SegHeaderWire`), footers (`SegFooterWire`), and block trailers (`SegBlockTrailerWire`) via `zerocopy`.
