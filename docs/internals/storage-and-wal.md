# Storage Engine, On-Disk Formats, and WAL

This living specification defines RizzDB's authoritative storage engine, `RZ*` binary file formats,
logical WAL, manifest edit log, out-of-row blob catalog, change-driven maintenance, online backup,
and consistency verification. See [architecture.md](architecture.md) for the crate DAG,
[mvcc-and-transactions.md](mvcc-and-transactions.md) for commit sequencing and MVCC horizons,
[indexes-and-segments.md](indexes-and-segments.md) for derived `.seg` indexes, and
[memory-and-io.md](memory-and-io.md) for `MemoryManager`, `SizeClassSlabCache`, `FilePool`, and
`IoBatch`.

## 1. Storage Model and Crate Boundaries

- **One authoritative LSM store per table:** Every table selects `TableStorage::Lsm` (row-primary)
  or `TableStorage::Column` (column-primary) at `CREATE TABLE`. Resident column projections are
  retired ([ADR-0035](../adr/0035-resident-projections-retired.md)); analytical tables store data
  directly in columnar LSM runs. `RefAuthority` (`RowStorage::Reference`, catalog tag `1`) is a
  test-only differential oracle gated behind `#[cfg(feature = "testing")]`; production builds reject
  reference-stored tables with `Error::Unsupported`.
- **LSM trees per table:** Every table owns `Tree::Rows` (tag `1`: `RowId -> row image`) plus one
  `Tree::Index(IndexId)` (tag `3`: `encoded_tuple || RowId -> RowId`) per ordered index. Keyed
  tables enforce primary keys via a catalog-owned ordered unique index
  (`Tree::Index(primary_key_index)`); the old `Keys` tree variant (tag `2`) is retired
  ([ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md)). Keyless tables have
  zero primary-key columns.
- **Crate layering:** `rizzdb-wire` (Tier-1 `#![no_std]`, zero `alloc`, panic-free `zerocopy` wire
  headers/footers and `BloomView`; [ADR-0116](../adr/0116-zerocopy-binary-layouts-and-panic-free-trust.md),
  [ADR-0117](../adr/0117-two-tier-no-std-crate-boundary-for-wire-kernels.md)) -> `rizzdb-log`
  (`Vfs`, WAL, manifest edit log, `Checkpointer`, recovery) -> `rizzdb-lsm` (`DeltaLog` memtables,
  `.run` codecs, `BlockCache`, compaction picker) -> `rizzdb-store` (`LsmAuthority`, `LsmEnv`,
  `LsmConfig`, shared `RowCache`, `BlobCatalog`, `CheckedVfs`, narrow table traits).

*Rationale:* [ADR-0014](../adr/0014-lsm-row-store.md), [ADR-0015](../adr/0015-column-primary-tables.md),
[ADR-0029](../adr/0029-ordered-secondary-indexes-as-table-trees.md), [ADR-0035](../adr/0035-resident-projections-retired.md),
[ADR-0090](../adr/0090-consolidate-primary-key-onto-ordered-unique.md).

## 2. Directory Layout and `RZ*` Binary Headers

A database lives in one flat directory behind `Vfs` ([`crates/rizzdb-log/src/vfs.rs`](../../crates/rizzdb-log/src/vfs.rs)). Every binary
file begins with an 8-byte `RZ*` magic whose offset-7 byte is its format version; id-named data
files (`<id:020>.<ext>`) carry a 16-byte common header (`magic[8] | file_id: u64 LE`) and are
referenced in the manifest by `FileRef { id: FileId, len: u64, footer_crc: u32 }`.

| Container | File Name | Header Magic | Footer / Envelope |
| --- | --- | --- | --- |
| Directory lock | `LOCK` | n/a | Exclusive `flock` + `(dev, ino)` set; never deleted |
| Manifest edit log | `MANIFEST-<n:020>` | `RZMAN\0\0\x0a` (v10) | Snapshot frame + salted CRC-32C edit frames |
| WAL segment | `wal-<ts:020>.log` | `RZWAL\0\0\x09` (v9) | 28 B salted header + 16 B frame headers (payload `FORMAT_VERSION = 10`) |
| WAL spare | `wal-spare-<n>.spare` | Preallocated zeros | Renamed atomically on segment rollover |
| System catalog | `<id:020>.sys` | `RZSYS\0\0\x01` | 16 B header + 32 B `SmallFooter` (`RZFT`) |
| Table full-state | `<id:020>.tbl` | `RZTBL\0\0\x01` | 16 B header + 32 B `SmallFooter` (`RZFT`, `testing` only) |
| LSM run | `<id:020>.run` | `RZRUN\0\0\x01` | 32 B header (`run_header_crc` at `28..32`) + 64 B footer (`RZRF`) |
| Legacy bitmap | `<id:020>.idx` | `RZIDX\0\0\x02` | 16 B header + 32 B `SmallFooter` (`RZFT`) |
| Derived segment | `<id:020>.seg` | `RZSEG\0\0\x01` | 16 B header + family metadata + `RZSF` footer |
| Out-of-row blob | `<id:020>.blb` | `RZBLB\0\0\x01` | 16 B header + `BLB1` chunked records + 32 B `RZBF` footer |
| WAL loss report | `lost-*.{wal,report,done}` | `RZLOST\0\x01` | Report body + 4 B CRC-32C (`InvalidRecordPolicy::StopBefore`) |
| Temp spill files | Query / txn / index spills | `RZSPLQ\0\x01` / `RZSPLT\0\x01` / `RZSPLI\0\x01` | Length/count-covered CRC-32C frames; poisoned on write error |

- **Format refusal & bootstrap:** `ManifestV2::decode_outcome` and [`segment::classify`](../../crates/rizzdb-log/src/wal/segment.rs) refuse older or
  newer format bytes (including legacy `NXMAN\0\0` and `NXWAL\0\0`) with
  `Error::UnsupportedFormat { file, kind, found, expected }`. Legacy manifest format bytes `1..9`
  are never skipped as torn fallbacks or deleted by bootstrap (`create` returns `DatabaseExists`);
  only format byte `0` checks CRC first so a zero-torn first sector still falls back to an older
  valid manifest. `Engine::create` removes only an explicit allow-list of interrupted-create
  leftovers (`LOCK` kept) and fails with `Error::DirectoryNotEmpty` on any foreign entry
  (`Vfs::list_other`). A manifest-less directory holding data fails `open` with `ManifestMissing`.
- **File ID lease:** `ManifestV2::next_file_id` leases `FILE_ID_LEASE = 1_024` IDs ahead via
  `EditOp::NextFileId` before handing out higher IDs. Unreferenced files with `id < next_file_id`
  are orphans; files at or above `next_file_id` belong to a torn newer manifest and are left intact
  and reported.

## 3. Logical WAL, Framing, and Crash Recovery

RizzDB logs only logical post-validation commits and DDL ([ADR-0002](../adr/0002-logical-only-wal.md)).

- **Segment & frame wire layouts (`rizzdb-wire` / [`crates/rizzdb-log/src/wal/`](../../crates/rizzdb-log/src/wal/)):**
  - *Segment header (`WalSegmentHeaderWire`, 28 B):* `RZWAL\0\0\x09 | first_commit_ts: u64 LE |
    salt: u64 LE | header_crc: u32 LE` (`salt` from `Vfs::random_u64`). When `preallocate = true`
    and `segment_size > 1 MiB`, `WalWriter` ramps zero-filled, pre-synced spares adaptively from
    `ADAPTIVE_MIN_SEGMENT_SIZE = 1 MiB` (`1 -> 2 -> 4 -> ... -> segment_size`).
  - *Frame header (`WalFrameHeaderWire`, 16 B):* `len: u32 LE | crc: u32 LE | synced_through: u64
    LE | payload`, with `crc = crc32c(salt_le || len_le || synced_through_le || payload)` so user
    payloads cannot forge valid frames inside torn tails. Limits: `MAX_RECORD = 16 MiB`,
    `MAX_CHUNK = 4 MiB`.
- **Record kinds (`FORMAT_VERSION = 10`):** `KIND_COMMIT = 1` (single-frame commit),
  `KIND_CATALOG = 2` (additive `CATALOG_KIND_VERSION_1..16`; see
  [mvcc-and-transactions.md](mvcc-and-transactions.md#8-transactional-ddl-and-catalog-durability)),
  `KIND_CATALOG_AND_COMMIT = 3` (`MIXED_KIND_VERSION_1 = 1`: atomic transactional DDL at `T` + DML
  at `T + 1`; `MIXED_KIND_VERSION_2 = 2`: atomic transactional DDL at `T` + chunked
  `TxnCommitRecord` at `T + 1` referencing preceding `KIND_TXN_CHUNK` frames for spilled/`> 16 MiB`
  staged-DDL rewrites; [ADR-0060](../adr/0060-transactional-ddl-via-staged-catalog-overlay-and.md)),
  `KIND_TXN_CHUNK = 4` (untimestamped `<= 4 MiB` mutation chunk;
  [ADR-0081](../adr/0081-large-transactions-are-wal-chunks-with-a-commit.md)),
  `KIND_TXN_COMMIT = 5` (timestamped chunked commit with chunk count, aggregate CRC),
  and `KIND_TXN_ABORT = 6` (optional early chunk discard).
- **Row mutations & partial-column updates:** Mutations encode stable `ColumnId` slots
  ([ADR-0020](../adr/0020-stable-column-ids-and-schema-evolution.md)) as `Put` (full after-image),
  `Delete` (`RowId`), or `Patch { base_ts, slots }` (tag `2`, ascending non-PK live slots). Table
  storage holds only full rows: live commits resolve the full after-image before `ApplySink::apply`;
  WAL replay loads the superseded row via `RowLookup::live`, verifies its commit timestamp equals
  `base_ts`, applies patched slots to `def.conform(base)`, and evaluates
  `IndexDef::referenced_columns()`. Values above `inline_value_threshold` encode as 24-byte
  `BlobRef`s in both `Put` and `Patch`.
- **Recovery & torn-group rules ([ADR-0023](../adr/0023-group-commit-and-watermarks.md)):**
  1. Load the highest-numbered valid `MANIFEST-*`, recover `.sys` catalog history and manifest
     components, preserving `.blb` files until replay validates WAL references.
  2. Stream WAL segments from `min(replay_from) + 1` with strict dense `commit_ts` contiguity
     (`prev + 1`), indexing `KIND_TXN_CHUNK` by `(txn_id, chunk_no)` and advancing `next_txn_id`
     past every valid frame (including orphan chunks and `KIND_TXN_ABORT`).
  3. An invalid frame at `pos` in the *last* segment is accepted as a torn tail only by inspecting
     CRC-verified post-tear frames (`torn_group_window`, never unverified torn bytes): every later
     valid frame must carry `synced_through < torn` (`torn = last_ts + 1`) and every timestamped
     post-tear frame must satisfy `ts >= min_ts` while advancing `min_ts = ts + 1` (allowing a
     zero-torn unsynced `KIND_TXN_CHUNK`/`KIND_TXN_ABORT` before an unsynced `ts == torn` frame,
     while rejecting `ts < torn` or duplicate/regressing timestamps as `WalCorrupted`). Covered
     chunk scanning (`WalReader::scan_covered_segment_for_chunks`) propagates non-`ENOENT`
     `Vfs::open_read` errors directly as `Error::Io`. Uncommitted `KIND_TXN_CHUNK`s at EOF are
     discarded; a `KIND_TXN_COMMIT` or `KIND_CATALOG_AND_COMMIT` v2 missing/mismatching chunks is
     `WalCorrupted`.
     `InvalidRecordPolicy::StopBefore` (default `Fail`) moves violating suffixes to `lost-*.wal`
     + `lost-*.report` after re-persisting.
  4. Re-persist replayed components into a new manifest and start a fresh WAL segment (never
     appending after a tear), validate WAL-referenced `.blb` files, and delete orphans below
     `next_file_id` (deferred and frozen to first checkpoint install if recovery wrote no manifest;
     kept and reported if a higher-numbered torn manifest exists).
- **WAL retention:** A sealed segment is deleted only when every manifest component's `replay_from`
  passes its last record and no active `FileHold` or `KIND_TXN_CHUNK` `WalHold` pins it.

## 4. Manifest Edit Log and Checkpointing

`Checkpointer` ([`crates/rizzdb-log/src/checkpoint.rs`](../../crates/rizzdb-log/src/checkpoint.rs)) is the single manifest writer
([ADR-0036](../adr/0036-manifest-edit-log.md)).

- **Snapshot + edit log:** `MANIFEST-<n:020>` holds a `ManifestV2` snapshot frame (`RZMAN\0\0\x0a`
  + salt + body + CRC-32C) followed by sequential edit frames (`salt | seq | len | crc32c |
  payload`, `seq >= 1`), decoded with zero-allocation `ManifestError` / `EditDecodeError`. A
  CRC-valid edit with higher `seq` after a bad frame is a hole (`CheckpointCorrupted`), never a
  fallback to an older manifest.
- **Components & edits:** Components track `System` (`.sys`), `Table` (`KIND_LSM`: `Tree::Rows` +
  `Tree::Index(id)` levels and `IndexTreeState`), `IndexSegments` (`KIND_INDEX_SEGMENTS = 6`, `.seg`;
  [ADR-0083](../adr/0083-derived-indexes-are-manifest-registered-segments.md)), and `Blobs`
  (`KIND_BLOBS = 7`, `.blb`; [ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md)).
  `ManifestEdit` applies `EditOp::{Checkpoint, Table(ComponentEdit), RemoveTable, Derived,
  NextFileId, IndexSegments, AddBlobs, RemoveBlobs}` atomically, where `ComponentEdit` is
  `Replace`, `RaiseReplayFrom`, `AddL0Runs` (idempotent by `FileId`, oldest-first prepend),
  `InstallBackfill`, or `ApplyLevelEdit` (rejecting stale removals).
- **Size cap, rolling, and cleanup:** `ManifestV2::encoded_len()` enforces
  `<= MAX_MANIFEST_LEN` (`64 MiB`) in memory *before* writing (`Error::Unsupported` on overflow,
  keeping the open log healthy). A new snapshot rolls when edits reach
  `max(MANIFEST_ROLL_MIN = 1 MiB, snapshot_bytes)`, when an edit would exceed `MAX_MANIFEST_LEN`,
  on first install after open, or after any failed append/sync. Failed appends/rolls close the log,
  strand new files, and suspend deletions until a later roll succeeds. Runtime cleanup never lists
  the directory: it unlinks superseded manifests + `sync_dir` *before* unlinking retired data files
  or WAL segments, using `Vfs::exists` on retries.
- **Checkpointing policy:** Regular checkpoints carry unchanged LSM `replay_from` forward without
  forcing small memtable flushes unless a table lacks a manifest entry, has uninstalled runs, or
  pins `>= checkpoint_wal_bytes / 2` of WAL. `Engine::checkpoint_flushing()` flushes all memtables
  and marks quiet trees explicitly idle for tombstone push-down.

## 5. Encoded Keys and LSM `.run` Formats

### 5.1 `RowId` and Memcomparable `Key`

- **`RowId { sequence: u64 }`:** 8-byte monotonic table-local identifier, never reused once durable.
- **`Key` ([`crates/rizzdb-core/src/key.rs`](../../crates/rizzdb-core/src/key.rs)):** Inline up to `Key::INLINE = 22` B, `Arc<[u8]>` above.
  Stored keys are capped at `MAX_ENCODED_KEY_BYTES = 16 KiB` (`16,376` B for primary keys to reserve
  the 8-byte big-endian `RowId` suffix in `Tree::Index(pk_id)`); probe keys are uncapped.
- **Prefix-free component encodings:** Sign-bit-flipped big-endian for `I16`/`I32`/`I64`, `Decimal`,
  `Date`, `Timestamp`, `Time`, and `Enum` (`sort_order: i64`); `0x00`/`0x01` for `Bool`; sign- or
  full-bit-flipped IEEE for `F32`/`F64`; 16 B BE for `Uuid` and `Interval` (`span_micros`); UTF-8
  with `0x00 -> 0x00 0xFF` and `0x00 0x00` terminator for `Text`; prefix-free `array_cmp` (`NULLS
  LAST`) for `Array(T)`. Ordered-index keys add nullable `0x00`/`0x01` prefixes and bitwise `!b`
  for `DESC` columns (`0xFF` for `DESC` NULLs). `KeyRange::prefix` derives prefix successor bounds.

### 5.2 `.run` Envelope, Entries Runs, and Columnar Runs

- **Envelope:** 32 B `RunHeaderWire` (`RZRUN\0\0\x01`, `file_id`, `tree`, `format`, `table`,
  `index`, and mandatory non-zero `run_header_crc` at bytes `28..32` across all formats `0, 2, 3, 4`)
  + data region + metadata under `meta_crc` (block index, `XXH64` Bloom filter at
  `DEFAULT_BLOOM_BITS_PER_KEY = 10` decoded zero-copy via `BloomView` and prefix-keyed on
  `Tree::Index`, `RunProps` with optional deduplicated `blob_ids`, and format-2 group directory) +
  64 B `RunFooterWire` (`RZRF`). Attached to `BlockCache` (`SizeClassSlabCache`,
  [ADR-0122](../adr/0122-sizeclassslabcache-and-unified-blockcache.md)), `RunHandle` holds O(1)
  `RunProps + RunMetaLoc` and caches index/filter/directory on demand (`Entry::Meta`,
  `META_PART_{INDEX,FILTER,DIR}`) with per-section CRC checks; `Drop` evicts by file in memory.
- **Entries runs (Formats `0`, `3`, `4`):** Format `3` (`ENTRIES_COMPRESSED_FORMAT`, default for
  `Tree::Rows`) uses `16 KiB` target blocks (`MAX_BLOCK_ENTRIES = 1_024`), prefix compression
  (`RESTART_INTERVAL = 16`), LEB128 varints, and optional LZ4 (`BLOCK_LZ4_FLAG`). Format `4`
  (`ENTRIES_DELTA_FORMAT`, default for `Tree::Index` with LZ4) prefix-compresses tuple prefixes and
  zigzag-delta-encodes trailing 8 B `RowId` owners and `commit_ts`. Legacy format `0` remains
  readable. Decoded entries blocks sit ready-to-read in `BlockCache`.
- **Columnar runs (Format `2`, `TableStorage::Column` `Tree::Rows`):** Contiguous `RowId` row
  groups targeting `[4_096, 65_536]` entries or `[64 KiB, 2 MiB]` bytes (shallow vs `L1+`), hard
  capped at `MAX_GROUP_ENTRIES = 2^20` and `MAX_GROUP_BYTES = 64 MiB` (default `max_group_bytes =
  16 MiB`, splitting single wide sequences via `continued`/`continues`). Closed groups buffer up to
  `cluster_bytes = 8 MiB` into **clusters** (`clustered` flag bit 3: chunk 0 across all groups,
  then chunk 1, ...) to minimize cold-read seeks. Each chunk carries its own CRC-32C; `clean`
  groups (`distinct == entries == puts`) omit kinds, and **dense** clean groups
  (`last_seq - first_seq + 1 == entries`) omit reading sequences (`seq[i] = first_seq + i`). Scans
  fill `BlockCache` only if projected chunks are `<= 1/4` of capacity; otherwise they peek with
  fused structural + canonical checks and `BoundedColumnSink` / ~4 MiB pull slices.
- **Typed encodings (`Encoding`, zero-alloc Analyze-then-Encode `choose_best_encoding`):**

| Tag | Encoding | Physical Types | Rank | Format / Notes |
| --- | --- | --- | --- | --- |
| `1` | `For` | `I16`, `I32`, `I64` | 0 | Biased FOR bit-packing; code-domain `select_i64` |
| `2`, `14` | `Float`, `Float32` | `F64`, `F32` | 0 | Canonical IEEE bits |
| `3` | `Bool` | `Bool` | 0 | Validity/value bitmap |
| `6` | `Rle` | `I64`, `Bool` | 1 | `runs \| FOR(ends) \| FOR(values)` or `first: u8`; O(log runs) lookup |
| `9` | `JsonShredded` | `Json` | 1 | `<= 128` sorted prefix-free typed subcolumns + optional residual `Json`; subcolumn zone pruning |
| `10` | `Delta2` | `I64` | 2 | Pure-Rust 128-value blocked delta-of-delta (`q >= 3`, [ADR-0050](../adr/0050-minimal-runtime-dependency-surface-and-optional.md)) |
| `11` | `FloatXor` | `F64` | 2 | Pure-Rust 128-value Gorilla/Chimp XOR bitstream (`q >= 2`) |
| `12`, `15` | `Int128`, `Interval` | `I128`, `Interval` | 0 | Fixed 16 B LE; `Interval` prunes via `ZoneValue::Int128(span_micros)` |
| `4`, `8`, `7`, `5` | `Dict`, `DictFsst`, `Fsst`, `Plain` | `I64`/`Text`/`Json`/`Bytes`/`Array` | 3–6 | Sorted dict (`4`), FSST dict (`8`), FSST (`7`, `<= 255` syms, `0xFF` escape), offsets+bytes (`5`) |
| `13` | `BlobMixed` | `Text`/`Json`/`Bytes`/`Array` | — | Groups with `BlobRef`s; sets column zone map to `None` |

- **Overlap-only columnar scans (`rizzdb_lsm::colscan`):** Let `b` be the smallest head `RowId`
  across all *other* sources. Isolated format-2 ranges strictly below `b` (1) skip whole groups
  excluded by zone maps with zero chunk I/O, (2) emit clean groups with `max_ts <= T` on a
  no-merge vectorized bulk path with late materialization (filter chunk first; gather others when
  selectivity `< 1/8`), or (3) resolve locally; only overlapping `RowId` ranges enter k-way merge.

## 6. Out-of-Row Blob Storage (`.blb`)

Non-PK `Text`/`Json`/`Bytes`/`Array` values above `EngineConfig::inline_value_threshold`
(`DEFAULT_INLINE_VALUE_THRESHOLD = 4 KiB`, up to `MAX_VALUE_BYTES = 1 GiB`) live in immutable
`<id:020>.blb` files ([ADR-0089](../adr/0089-out-of-row-blob-storage-for-large-values.md)):

- **Format & inline sidecar:** 16 B `RZBLB\0\0\x01` header + records (24 B `BLB1` header with
  `BlobKind` `1=Text, 2=Json, 3=Bytes, 4=Array`, `payload_len`, `payload_crc`, `chunk_count`, plus
  `BLOB_CHUNK_BYTES = 1 MiB` CRC-32C chunks) + 32 B `RZBF` footer (O(1) open check). Public `Value`
  stays pure; `Row` holds an optional `Arc<[(u16, BlobKind, BlobRef)]>` sidecar (`BlobRef` = 24 B:
  `file_id | offset | len | crc`; WAL/row tags `11/12/13/20`). Unprojected columns and compaction
  copy `BlobRef`s without touching `.blb` files. `Txn` read exits resolve projected blobs lazily
  via `VfsBlobReader` (shared `FilePool`, [ADR-0106](../adr/0106-unified-bounded-filepool-shared-across-run-and.md))
  wrapped in `BudgetedBlobReader` (`MemoryManager::reserve_hard`,
  [ADR-0113](../adr/0113-per-collection-rust-1-100-allocator-integration.md),
  [ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)) while `ChunkBudget`
  accounts for projected `BlobRef::len`.
- **Durability & GC:** Transactions pre-sync `.blb` files + `sync_dir` outside `COMMIT` before WAL
  append, unlink them on abort/savepoint rollback, and register committed blobs in `BlobCatalog`
  and `ManifestV2` (`EditOp::AddBlobs`). GC retires a `.blb` only when absent from all live/retained
  memtables and runs (`RunProps::blob_ids`) and `observed_ts <= manifest.min_replay_from()`, then
  forgets it from `FilePool` and deletes it via `RetireQueue` once unpinned by `FileHold`.

## 7. `LsmAuthority`, Storage Policy, and Maintenance

- **Narrow traits ([`crates/rizzdb-store/src/table.rs`](../../crates/rizzdb-store/src/table.rs)):** `TableReader` has 11 orthogonal methods
  (`lower`, `get`, `multi_get`, `scan`, `scan_columns_owned`, `index_get`, `index_probes`,
  `index_entries`, `index_entries_count`, `index_range`, `estimate`, plus
  `TableReaderExt::index_probe`); `ApplySink`, `DurableComponent`, `Gc`, and `TableProbe` isolate
  writes, checkpoints, GC, and probes (`TableReader`, `ApplySink`, `Gc` are enforced in `xtask`
  `REGULATED_TRAITS`, [ADR-0119](../adr/0119-automated-trait-conformance-registry-wrapper.md)).
  Commits apply only to touched tables; table coverage upper bound is `visible_ts`. `LsmEnv` owns
  one shared 16-shard `RowCache` (on `SizeClassSlabCache`) keyed by `[table_id_le: 4][pk_bytes]`
  via `TableRowCache`; `MemoryManager` bounds caches and write buffers
  ([ADR-0088](../adr/0088-unified-memorymanager-for-engine-query-txn-spill.md)).
- **Change-volume policy (no clock reads):** Memtables freeze when full, under memory pressure, or
  after `checkpoint_wal_bytes` (`64 MiB`) of WAL since their first entry (no age timer). Leveled
  compaction (7 levels, L1 `32 MiB`, ratio `10`, `run_target_bytes = 8 MiB`) merges L0 -> L1 only
  when L1 overlap `O == 0` or (`n >= l0_trigger` (`4`) and `bytes(L0) * l0_overlap_ratio >= O`,
  `l0_overlap_ratio = 2`); otherwise tiered intra-L0 merges (`>= l0_trigger` contiguous runs within
  4× size ratio, unsplit) or smallest adjacent pair at `l0_stop - 2` (`Picker::intra_l0` expands
  across same-ts chunked-commit runs). Tombstones drop only at/below `version_horizon` with no
  older overlapping run; idle L0 tombstone push-downs run after `checkpoint_wal_bytes` of idle WAL
  within `max(C, 4 * (B0 + O))` (or once after `checkpoint_flushing`). Proportional slowdown
  (`l0_slowdown = 8`, `slowdown_max_delay = 2 ms`) precedes hard stalls (`l0_stop = 12`,
  `max_frozen = 2`, `stall_timeout = 60 s` -> `WriteStalled`); `LsmAuthority::compaction_trees`
  prioritizes trees by L0 pressure tier. Without workers, a stalled helper at `l0_stop` uninstalled
  runs may run a table-only checkpoint outside `COMMIT`.
- **Maintenance driver & SQL:** `WorkerPool` (`Maintenance::Background { workers: 2 }` default,
  `100 ms` fallback tick, `TaskHandle::wake`, 1 s `Gc` task, opt-in `TaskName::Scrub`,
  `BackgroundError`, `EventSink`, `Engine::settle`). SQL `CHECKPOINT`, `COMPACT [TABLE]`
  (`Error::NotAnLsmTable` on non-LSM; [ADR-0125](../adr/0125-typed-queryerrorkind-cancelkind-and-single.md)),
  `VERIFY [DATABASE]`, and `ANALYZE` fail inside transactions and require `--allow-maintenance`
  (`42501`) over `pgwire` ([ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md)).

## 8. VFS, Direct-Run Bulk Load, Backup, and Verification

- **`Vfs` & I/O:** Required methods include `lock()` (`StdVfs` `flock` on `LOCK` + in-process
  `(dev, ino)` `HELD_LOCKS`; `SimVfs` crash-cleared flag), `exists(name)`, and copy-only
  `export(name, len, dest, to)` (never sharing inodes). Multi-block reads use `IoBatch` (`io_uring`
  over `WorkSlab`s with `pread` fallback, [ADR-0123](../adr/0123-closure-scoped-io-uring-iobatch-over-workslabs.md))
  and one bounded `FilePool` (`DEFAULT_MAX_OPEN_RUNS = 512`, [ADR-0106](../adr/0106-unified-bounded-filepool-shared-across-run-and.md)).
- **Direct-run `bulk_load`:** Sole WAL-bypassing write path ([ADR-0002](../adr/0002-logical-only-wal.md)).
  On an empty LSM table with no secondary indexes (`primary_key_index` allowed), encodes rows via
  `Executor` workers into deep (`LEVELS - 1`) `Rows` + `Tree::Index(pk_id)` runs and `.blb` files
  at `load_ts = t0 + 1`, installs an atomic `ManifestEdit` (`Checkpoint` + runs + `RaiseReplayFrom`
  requiring exact `replay_from == t0`) under `CommitFence::enter_exclusive_manifest`, records
  `ConflictTable::record_bulk_load`, and advances WAL (`Durable::advance_for_bulk_load`). Ambiguous
  manifest sync poisons the engine. Refuses to straddle active backup `FileHold` or in-flight
  chunked `WalHold`, falling back by `BulkLoadMode`: `BestEffort` (5,000-row WAL batches), `Atomic`
  (single WAL txn, used by `COPY FROM STDIN`), or `DirectOnly` (zero rows on error).
- **Online `BACKUP TO`:** Locks empty `dest`, acquires `FileHold` on manifest `M` *before* sealing
  the WAL to `T` (so `M.replay_from <= T`), exports `M`'s files, committed `.blb`s (`created_ts <=
  T`), and sealed WAL segments `M.min_replay_from + 1..=T`, calls `dest.sync_dir()`, and writes a
  fresh-salt `MANIFEST` snapshot **last** + `dest.sync_dir()`. Non-crash error cleanup deletes the
  manifest + `sync_dir` as a barrier first. Over `pgwire`, `BACKUP TO` is confined under
  `--backup-root` via `O_DIRECTORY | O_NOFOLLOW` descriptor walks with cooperative cancellation
  ([ADR-0105](../adr/0105-security-invariants-trust-boundaries-pre-auth.md)).
- **Online `verify`, scrubbing, and offline CoW `verify`:**
  - *Online `Engine::verify` / `VERIFY DATABASE`:* Holds `FileHold` + blob-GC hold + read-only
    snapshot; streams all manifest files (`.run` via `ChunkMode::Unaccounted` without touching
    `BlockCache`; `.blb` via `<= 1 MiB` buffer) and held WAL segments; detects orphans; scans via
    `Txn::scan_chunks_raw` to verify unresolved `BlobRef`s before resolving, runs `check_row`, and
    cross-checks PK, ordered, bitmap, JSON bitmap, and FTS indexes.
  - *Background scrubbing (`TaskName::Scrub`):* Opt-in rate-limited worker using live-pruned
    `scrubbed_in_cycle` over the held manifest, emitting `Event::ScrubCorruption` and `rizzdb_scrub_*`.
  - *Offline `rizzdb-server verify --data <dir>`:* Strictly read-only (works on `chmod -R a-w`).
    Stage 1 validates raw on-disk files directly on `StdVfs::open_read_only` with
    `require_clean_tail = true` so torn tails and corrupt `.seg` files are never masked; Stage 2
    opens a temporary `Engine` on `ReadOnlyOverlayVfs` (in-memory copy-on-write overlay, zero disk
    writes), replays uncheckpointed WAL in memory, reports `RecoveryReport`, and runs full
    cross-structure verification.
