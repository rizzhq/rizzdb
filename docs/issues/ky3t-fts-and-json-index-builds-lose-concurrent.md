---
id: ISS-ky3t
title: "FTS and JSON index builds lose concurrent commits; FTS reads ignore the snapshot, flip projected booleans, and swallow read errors"
status: planned
priority: P0
milestone: MS-0019
depends: []
split-from: ISS-w2e6
created: 2026-12-09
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
