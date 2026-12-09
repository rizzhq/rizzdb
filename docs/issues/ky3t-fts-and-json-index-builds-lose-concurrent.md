---
id: ISS-ky3t
title: "FTS and JSON index builds lose concurrent commits; FTS reads ignore the snapshot, flip projected booleans, and swallow read errors"
status: done
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-w2e6
created: 2026-12-09
adrs: [ADR-0046]
closed: 2026-12-09
---

# ISS-ky3t — FTS and JSON index builds lose concurrent commits; FTS reads ignore the snapshot, flip projected booleans, and swallow read errors

## Goal

Bring `.fts` (`FtsStore`) and `.jbm` (`JsonBitmapStore`) sidecar indexes under the verified
transactional, durability, and MVCC contracts of the core engine, fixing all findings from Astra
([findings #1–#2](../reviews/2026-12-09-astra.md)), Fable
([findings B1, B3, B5](../reviews/2026-12-09-fable.md)), and Carbon
([finding D7](../reviews/2026-12-09-carbon.md)):

- **Online build & manifest lifecycle (B1 / Carbon D7.1, D7.5):** Register in-progress `.fts` and
  `.jbm` builds *before* dropping `CommitSection`, pin a snapshot during the scan, catch up all
  concurrent commits (mirroring `build.rs` / `ADR-0030`), track sidecars in `ManifestV2`
  (`ADR-0036`) with orphan cleanup on crash during `DROP INDEX`, and stop holding the index read
  lock across full disk serialization in `persist_one` (which stalls concurrent commits).
- **Async durability race (B5 / Carbon D7.2):** Call `make_durable(ts)` before stamping
  `persisted_ts` on disk during `checkpoint()` and reject/rebuild sidecars whose `persisted_ts`
  exceeds the recovered `visible_ts`.
- **MVCC snapshot isolation & own writes (Astra #1 / B3 / Carbon D7.3):** Make FTS membership,
  corpus statistics (`bm25()`), and top-K refill snapshot-consistent and aware of the transaction's
  uncommitted inserts/updates/deletes; wrap `Txn::fts_search` in `self.guarded(...)` (enforcing
  `SnapshotTooOld` and row conformance); conform `Database::fts_search` rows and column metadata
  to `live_columns()` (fixing the post-`DROP/ADD COLUMN` panic).
- **Top-K projected boolean corruption (Astra #2):** Fix `fts_pushdown.rs` where
  `SELECT id, fts_match('oled') FROM docs WHERE fts_match('laptop') ORDER BY bm25() DESC LIMIT 1`
  flips the projected boolean from `true` to `false`.
- **Error propagation & decoder bounds (B5 / Carbon D7.4–D7.5):** Propagate `StorageCorrupted` /
  `Io` errors from lazy `.fts` dictionary/posting reads (no `.ok()` swallowing), guard `u16` token
  lengths and unchecked offset additions/pre-validation allocations in `fts/disk.rs` and
  `fts/mod.rs`, and replace/bound dense `doc_lengths: Vec<u16>` + guard `RowId.sequence > u32::MAX`.

When this closes: concurrent commits during index build are never lost, FTS/JSON reads match a
snapshot scan (including own writes, `bm25()` scores, projected predicates, and `ALTER TABLE`),
corrupted `.fts` files return `StorageCorrupted`, and fast-tier regression tests cover every case
(model & crash-loop coverage follow in `MS-0009` / `ISS-0017`).

## Outcome

- **Online build & sidecar lifecycle (`crates/rizzdb-txn/src/{fts.rs,json_bitmap.rs,checkpoint_capture.rs,lib.rs,lsm/env.rs}`):**
  - `create_fulltext_index` and `create_json_bitmap_index` now pin the snapshot (`MaintenancePurpose::Build`) and register the building entry *before* releasing `CommitSection`, scan outside the commit lock (guarding the `clean_group_doc_ids` `u32` fast path against `RowId.sequence > u32::MAX`), and replay all concurrent commits buffered during the scan under the index write lock before marking the index live (discarding cleanly if dropped concurrently).
  - `persist_one` clones a lightweight snapshot (`snapshot_for_persist()` / bitmap clone) under a brief read lock and performs `make_durable(ts)` + disk serialization + atomic rename outside the lock, avoiding write stalls and guaranteeing WAL durability before stamping `persisted_ts`.
  - `Engine::open` rejects/rebuilds any `.fts`/`.jbm` sidecar whose `persisted_ts != visible_ts`, skips dropped tables, and sweeps orphaned `fts-*.fts(.tmp)` / `jbm-*.jbm(.tmp)` files against the recovered durable catalog. `remove_index` marks the entry dropped, unlinks sidecar + `.tmp`, and `sync_dir`s.
- **MVCC snapshot isolation, own writes, projected booleans, and `ALTER TABLE`:**
  - `Txn::fts_search` and `Txn::fts_rank_scored` now run inside `self.guarded(Some(table), ...)`, serve clean snapshots on the fast path, overlay recent commits and uncommitted `self.writes` via `search_with_overlay` / `search_top_k_with_overlay` (updating `df`, `doc_count`, `total_doc_len`, and BM25 top-K refill), fall back to an exact snapshot scan when building, reading an ancient snapshot, or encountering `u64` `RowId`s, and conform committed rows via `self.conformer(table)`.
  - `Txn::json_bitmap_query` falls back (`NotCovered`) while building or when `u64` `RowId`s are present.
  - `fts_pushdown.rs` now populates `match_sets` for every `extra in &plan.all_match_specs` in the Top-K fast path so projected `fts_match(...)` booleans match the actual documents.
  - `Database::fts_search` projects `hits.table_def.live_columns()` so post-`DROP/ADD COLUMN` rows and metadata stay aligned.
- **Error propagation & decoder bounds (`crates/rizzdb-index/src/fts/`):**
  - Removed all `.ok()` error swallowing in lazy `.fts` dictionary/posting reads so corrupt blocks propagate `Error::StorageCorrupted` / `Error::Io`.
  - Added `MAX_TOKEN_BYTES = 1024`, `try_from` length checks (no lossy `as u16`/`as u32`), checked offset arithmetic, pre-allocation caps on `dict_block_count`/`entry_count`, and bounded dense `doc_lengths` (`MAX_DENSE_DOC_LENGTHS = 4M`) plus an optional CRC32C-checked sparse `doc_lengths` section in the existing v4 footer.
- **Decisions & verification:** Amended `ADR-0046`. Added fast-tier unit and integration tests covering lazy disk corruption, sparse high `doc_id` roundtrips, overlay BM25 equivalence, Top-K projected booleans + MVCC own writes, future-`persisted_ts` rejection, orphan sweep + `ALTER TABLE` conformance, and concurrent commits during online FTS/JSON bitmap builds.

