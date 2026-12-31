# ADR-0089 — Out-of-row blob storage for large values

- **Status:** accepted
- **Created:** 2026-12-18
- **Amends:** [ADR-0002](0002-logical-only-wal.md), [ADR-0006](0006-snapshot-registry-and-gc-horizon.md), [ADR-0014](0014-lsm-row-store.md), [ADR-0015](0015-column-primary-tables.md), [ADR-0018](0018-wal-v2-manifest-v2-and-io.md), [ADR-0027](0027-partial-column-update-records.md), [ADR-0034](0034-column-run-format-v2-and-no-merge-scan.md), [ADR-0036](0036-manifest-edit-log.md), [ADR-0040](0040-online-backup.md), [ADR-0051](0051-direct-run-bulk-load-and-executor-based-parallel.md), [ADR-0053](0053-unified-rz-on-disk-magic-headers-and-format.md)
- **Amended by:** [ADR-0101](0101-read-only-offline-verify-via-copy-on-write-vfs.md), [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md), [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md), [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md), [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)
- **Related:** [ADR-0088](0088-unified-memorymanager-for-engine-query-txn-spill.md), [ADR-0092](0092-online-consistency-checker-and-background.md)

## Context

Rows are encoded inline into WAL frames (capped at `MAX_RECORD = 16 MiB` and `MAX_CHUNK = 4 MiB`), memtable arenas, LSM row blocks (`16 KiB`), and column row groups (`16–64 MiB`). A single value above a few MiB fails with `TransactionTooLarge`, and wide rows with large `Text`/`Json`/`Bytes` columns bloat memtables, caches, compaction I/O, and scans even when those columns are unprojected or filtered out.

## Decision

1. **Inline threshold and 1 GiB ceiling.** Any non-primary-key `Value::{Text, Json, Bytes}` whose byte length exceeds `LsmConfig::inline_value_threshold` (default `DEFAULT_INLINE_VALUE_THRESHOLD = 4 KiB`) is stored out of row in an immutable `<id:020>.blb` file (`FileKind::Blob`, magic `RZBLB\0\0\x01`, 32-byte `RZBF` footer). The maximum single value length is raised to `MAX_VALUE_BYTES = 1 GiB` (`1 << 30`). Primary-key and ordered-index keys remain bounded by `MAX_ENCODED_KEY_BYTES = 16 KiB`.
2. **Chunked CRC-32C blob format.** Each blob record in a `.blb` file carries a 24-byte header (`BLB1`, `BlobKind`, `flags`, `payload_len: u64`, `payload_crc: u32`, `chunk_count: u32`) followed by `BLOB_CHUNK_BYTES = 1 MiB` CRC-32C-checked chunks so values up to 1 GiB stream to/from `Vfs` without duplicating the full buffer. On open, `.blb` files validate in O(1) via their 16-byte header and 32-byte `RZBF` footer.
3. **Inline `BlobRef` sidecar on `Row` and storage encodings.** Public `Value` stays pure and unchanged. `Row` carries an optional `Arc<[(u16, BlobKind, BlobRef)]>` sidecar (`None` for inline rows) where `BlobRef` is 24 bytes (`file_id`, `offset`, `len`, `crc`). `codec` adds value tags `11`/`12`/`13` (`BlobText`/`BlobJson`/`BlobBytes`), `DeltaLog` stores `(BlobKind, BlobRef)` via a high-bit arena tag, column runs add `Encoding::BlobMixed = 13` (used only for groups containing blobs, setting their column zone map to `None`), and `RunProps` records deduplicated `blob_ids` (encoded only when non-empty).
4. **Lazy read-boundary resolution and bounded scan batches.** Unprojected columns and filtered-out rows skip `BlobRef`s in O(1) without touching `.blb` files; compaction copies `BlobRef`s without reading `.blb` files. All `Txn` read exits resolve projected `BlobRef`s via `BlobReader` before returning `Row`/`Batch` to callers, while `ChunkBudget` accounts for projected `BlobRef::len` so wide-row scans yield bounded batches instead of spiking memory.
5. **Durability, manifest tracking, backup, and MVCC GC.** Transactions stage `.blb` files outside `COMMIT` (allocated via `Checkpointer::allocate`), sync them + `sync_dir()` before WAL append, delete them on abort/savepoint rollback, and record `(table, FileRef, commit_ts)` in an in-memory `BlobCatalog` on commit. `ManifestV2` adds `KIND_BLOBS = 7` (`EditOp::AddBlobs` / `EditOp::RemoveBlobs`); checkpoints, flushes, and `bulk_load` install live blobs into `ManifestV2`. Pre-replay recovery preserves `.blb` files until WAL replay validates and installs every WAL-referenced `.blb`, then post-replay cleanup sweeps uncommitted `.blb` orphans. Online backup exports both `held.files()` and committed `.blb` files with `created_ts <= backup_ts`, recording them in the backup's manifest copy. GC retires a `BlobEntry` only once its `FileId` is absent from all live/retained memtables, runs, and reference versions of its table AND `observed_ts <= manifest.min_replay_from()`, then deletes via `RetireQueue` once no `FileHold` pins it.

## Alternatives considered

- **Streaming 1 GiB blobs through the WAL (`KIND_BLOB_CHUNK`):** doubles write amplification (2 GiB written for 1 GiB inserted) and floods small WAL segments under tight `memory_budget` (`segment_cap`). Syncing `.blb` before WAL append and validating/installing on recovery and backup preserves crash atomicity and backup consistency with 1× write amplification.
- **Adding a `BlobRef` variant to public `Value`:** breaks exhaustive `match` on `rizzdb::Value` and risks leaking unresolved references into SQL/exec/user code. Keeping `BlobRef` in `Row`'s private sidecar and storage codecs enforces resolution at `rizzdb-txn` read boundaries.

## Consequences

- Rows with values up to 1 GiB commit through tiny WAL frames, stay compact in memtables/`RowCache`/runs/compaction, and never load unprojected wide columns during scans.
- On-disk format adds `FileKind::Blob` (`.blb`), `ManifestV2` entry kind 7, `EditOp` tags 7–8, `codec` value tags 11–13, `RunProps` optional trailing `blob_ids`, and column `Encoding::BlobMixed = 13` (all byte-identical when no blobs are stored).
- Multi-blob `.blb` files are reclaimed as a unit once all blobs in the file are dead; per-blob compaction of partially dead `.blb` files can be added later if workloads update small fractions of large multi-blob files.

## Amendments

### 2026-12-22 — [ADR-0101](0101-read-only-offline-verify-via-copy-on-write-vfs.md)

Verifies raw unresolved `row.blobs()` via `Txn::scan_chunks_raw` before blob resolution during consistency checks.

### 2026-12-23 — [ADR-0104](0104-native-binary-arrayval-order-preserving-array.md)

Adds `BlobKind::Array = 4` (`TAG_BLOB_ARRAY = 20`) for zero-copy out-of-row `.blb` storage of large `ArrayVal` payloads.

### 2026-12-23 — [ADR-0106](0106-unified-bounded-filepool-shared-across-run-and.md)

Routes `VfsBlobReader` `.blb` reads through `FilePool` (`get_unverified_len`) and forgets `.blb` entries before deletion.

### 2026-12-24 — [ADR-0113](0113-per-collection-rust-1-100-allocator-integration.md)

Bounds `read_blob_metered` allocations with `MemoryManager::reserve_hard` rather than unbounded `reserve_tracked`.

### 2026-12-28 — [ADR-0119](0119-automated-trait-conformance-registry-wrapper.md)

Switches `xtask` `budgeted_blob_reads` to crate-wide opt-out across 9 production crates and enrolls `BudgetedBlobReader` in `FORWARDING_WRAPPERS`.
