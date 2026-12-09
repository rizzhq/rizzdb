---
id: ISS-q8k5
title: "Serialize direct bulk_load against active online backup manifest holds"
status: planned
priority: P0
milestone: MS-0018
depends: []
split-from: ISS-jqcp
created: 2026-12-09
---

# ISS-q8k5 — Serialize direct bulk_load against active online backup manifest holds

## Goal

During `ISS-jqcp`'s independent architecture review, we found a data-safety race between
`Engine::backup` (`ADR-0040`) and direct-run `Engine::bulk_load` (`ADR-0051`):

- `Engine::backup` (`crates/rizzdb-txn/src/backup.rs:149–154`) holds manifest `M_0`
  (`checkpoint_ts = t0`) before calling `seal_for_backup()` (`backup_ts = T`), assuming every
  commit in `(t0, T]` is present in the WAL.
- Direct-run `Engine::bulk_load` (`crates/rizzdb-txn/src/checkpoint_capture.rs:986–1205`) writes
  table runs directly to `LEVELS - 1`, installs manifest `M_1` (`checkpoint_ts = t0 + 1`), and
  advances the WAL past `t0 + 1` via `Durable::advance_for_bulk_load`
  (`crates/rizzdb-log/src/lib.rs:180–192`, `self.wal.advance_to(load_ts)`) **without writing a WAL
  record** and **without checking for active manifest holds**.
- If a direct `bulk_load` runs between `BackupPoint::Held` and `BackupPoint::Sealed`, the backup
  exports `M_0` (missing the bulk-loaded runs) alongside WAL segments sealed at `T >= t0 + 1`
  that have no record for `t0 + 1` — violating `ADR-0040` and causing backup corruption or silent
  loss of bulk-loaded data on restore.

When this issue closes:
- Direct-run `bulk_load` never installs a WAL-less checkpoint while a backup hold is active (either
  falling back to WAL-logged `bulk_load_batched` when a hold is present under the manifest lock, or
  serializing `backup` steps 2–3 with `bulk_gate` so `hold()` and `seal_for_backup()` cannot
  straddle a direct `bulk_load`).
- A regression test using `BackupPoint::Held` hooks proves that running `bulk_load` concurrently
  with `Engine::backup` produces a valid, recoverable backup containing exact snapshot state.
