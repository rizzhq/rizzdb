---
id: ISS-ysfa
title: "Out-of-row storage for large values"
status: done
priority: P2
milestone: MS-0041
depends: []
created: 2026-12-15
adrs: [ADR-0089]
closed: 2026-12-18
---

# ISS-ysfa — Out-of-row storage for large values

## Goal

A row must fit one 16 MiB record and wide rows cause memory spikes in scans. Store values above a threshold out of row with a reference in the row, raising the value limit to 1 GiB.

## Behavior

- **Out-of-row threshold & 1 GiB ceiling (`ADR-0089`):** Non-primary-key `Value::{Text, Json, Bytes}` values exceeding `LsmConfig::inline_value_threshold` (default `4 KiB`, configurable for testing) are stored out of row in immutable CRC-32C-checked `<id:020>.blb` files (`FileKind::Blob`, `RZBLB\0\0\x01`, 1 MiB chunks, 32 B `RZBF` footer). Single values up to `MAX_VALUE_BYTES = 1 GiB` are accepted across `Txn::insert`, `Txn::update`, `Engine::bulk_load`, and parameterized SQL; values above 1 GiB fail cleanly with `Error::TransactionTooLarge`.
- **Compact storage representation:** `Row` carries an optional sidecar of `(slot, BlobKind, BlobRef)` (24 B per ref; `None` for inline rows), encoded via `codec` tags `11`/`12`/`13`, `DeltaLog` high-bit arena tags, `RunProps::blob_ids`, and column `Encoding::BlobMixed = 13`. WAL frames, memtables, `RowCache`, row/column runs, `Reference` `.tbl` checkpoints, and compaction store only the 24-byte `BlobRef` without copying or reading `.blb` payloads.
- **Lazy resolution & bounded scan memory:** Unprojected columns and filtered-out rows skip `BlobRef`s with zero `.blb` I/O. Projected `BlobRef`s resolve at `rizzdb-txn` read boundaries (`debug_assert!(!row.has_blobs())`) while `ChunkBudget` counts projected `BlobRef::len` so wide-row scans stream bounded batches rather than spiking memory.
- **Crash recovery, online backup, and MVCC GC:** Staged `.blb` files are synced + `sync_dir()` before WAL append and deleted on abort/savepoint rollback. `ManifestV2` (`KIND_BLOBS = 7`, `EditOp::AddBlobs` / `EditOp::RemoveBlobs`) tracks live `.blb` files; recovery preserves `.blb` files across WAL replay, validates and installs WAL-referenced `.blb` files, and sweeps uncommitted `.blb` orphans afterward. Online backup exports both manifest blobs and newly-committed `<= backup_ts` blobs. GC retires dead `.blb` files via `RetireQueue` once unreferenced across all live/retained versions and `observed_ts <= manifest.min_replay_from()`.

## Tests

- Unit tests in `rizzdb-core` (`Row` blob sidecar) and `rizzdb-log` (`BlobFileWriter` / `read_blob` multi-chunk roundtrip, CRC corruption detection, `validate_blob_file` O(1) footer check, `codec` tags 11/12/13 + `skip_value`/`append_walked_row_slots`, `ManifestV2` `AddBlobs`/`RemoveBlobs` roundtrip & undo).
- Unit tests in `rizzdb-lsm` (`DeltaLog`, row run, column run `Encoding::BlobMixed`, and compaction preserving `BlobRef`s & `RunProps::blob_ids` without reading `.blb` files).
- Integration & crash tests in `rizzdb-txn` and `rizzdb-query`:
  - `Row`, `Column`, and `Reference` parity for `Text`, `Json`, and `Bytes` above the inline threshold, including `> 16 MiB` values (e.g. 20 MiB+ in fast tests, plus a > 1 GiB rejection check and a 1 GiB write/read verification test);
  - Unprojected scan on wide rows proves `FileReadBytes` does NOT read `.blb` payloads, and projected wide-row scan stays bounded in batch memory;
  - Partial-column `UPDATE` (`PATCH`), `DELETE`, `SAVEPOINT`/`ROLLBACK`, `DROP TABLE`, `TRUNCATE`, `bulk_load`, FTS/JSON/ordered indexes over out-of-row values;
  - Crash recovery (committed WAL-only `.blb` survives and registers; uncommitted `.blb` is swept as orphan; corrupt `.blb` fails cleanly);
  - Online backup during concurrent large-value commits restores cleanly;
  - MVCC GC reclaims dead `.blb` files after `DELETE`/`UPDATE` + `compact` + `checkpoint` while preserving `.blb` files pinned by an open snapshot.

## Outcome

- **Implemented (`ADR-0089`):**
  - `rizzdb-core`: `BlobKind`, 24-byte `BlobRef`, `BlobReader`, `MAX_VALUE_BYTES = 1 GiB`, optional `Row` blob sidecar (`Row::with_blobs`, `resolve_slot`, `resolve_all`, `projected_bytes` counting `BlobRef::len`).
  - `rizzdb-log`: `FileKind::Blob` (`<id:020>.blb`, `RZBLB\0\0\x01`, 1 MiB CRC-32C chunks, 32-byte `RZBF` footer), `BlobFileWriter`, `validate_blob_file`/`validate_blob_file_unreferenced`, `read_blob`, `VfsBlobReader`, WAL `codec` tags `11`/`12`/`13`, `ManifestV2` (`KIND_BLOBS = 7`, `EditOp::AddBlobs` / `EditOp::RemoveBlobs`), `remove_non_blob_orphans`, and `recovery::patch_image` blob preservation.
  - `rizzdb-lsm`: `DeltaLog` high-bit blob tags, column `Encoding::BlobMixed = 13`, zero-`.blb`-read compaction and `GroupTable::value` / unprojected & filtered `colscan`, `RunProps::blob_ids`, and `ChunkBudget` byte bounding using `ChunkId::Kinds` + `BlobRef::len`.
  - `rizzdb-txn` & `rizzdb-query`: `EngineConfig::inline_value_threshold` (default `4 KiB`), `StagedBlobs` with savepoint/abort cleanup and `max_transaction_bytes` accounting, shared `Arc<BlobCatalog>` registering blobs atomically on both durable L0 flush (`LsmAuthority::install_flush`) and checkpoint (`write_and_install_with_bitmaps`), `bulk_load` blob externalization, recovery WAL + LSM run blob registration and orphan sweep, online backup export with GC hold, MVCC blob GC via `RetireQueue`, secondary index resolution (ordered, bitmap, JSON bitmap, FTS, own-write overlays, `CREATE INDEX`, `ALTER TABLE ADD/DROP COLUMN`), and SQL end-to-end support.
  - `docs/architecture.md`: documented `.blb` file layout, recovery registration, online backup, and MVCC blob GC.
- **Independent diff review:** Fresh-agent review identified 3 P0 (L0 flush crash blob loss, checkpoint/flush `AddBlobs` manifest race, `ALTER TABLE ADD/DROP COLUMN` stripping uncommitted `BlobRef`s), 2 P1 (`update_columns` `skip_index` upgrade mismatch, own-write overlay and public read boundary resolution), and 3 P2 issues; all 8 were fixed and covered by 4 dedicated regression tests.
- **Verification:** 13/13 new blob tests (`rizzdb-lsm`, `rizzdb-txn`, `rizzdb-query`), `scripts/check-closeout.py --differentials` (313/313 passed), and `scripts/check-closeout.py --pre-push` (14/14 steps, 1549/1549 ci tests, 9/9 bench fast tests; local `compat-smoke` skipped due to missing PG19/psycopg on devbox, verified on push CI).

