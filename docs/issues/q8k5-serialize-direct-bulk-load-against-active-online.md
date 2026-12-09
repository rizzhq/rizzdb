---
id: ISS-q8k5
title: "Serialize direct bulk_load against active online backup manifest holds"
status: done
priority: P0
milestone: MS-0018
depends: []
split-from: ISS-jqcp
created: 2026-12-09
closed: 2026-12-09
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

## Behavior

- Added `Checkpointer::has_active_holds(&self) -> bool` in `crates/rizzdb-log/src/checkpoint.rs`.
  Callers holding the manifest mutex are strictly linearized with `Checkpointer::hold()`.
- Updated `EngineInner::bulk_load` in `crates/rizzdb-txn/src/checkpoint_capture.rs`:
  1. Checks `has_active_holds()` before `checkpoint_flushing()` and again under `checkpoint_run` +
     `manifest`; if any online backup hold is active, falls back cleanly to WAL-logged
     `bulk_load_batched` so no WAL-less checkpoint can be installed while a backup holds an older
     manifest (`ADR-0040`, `ADR-0051`).
  2. Re-checks `manifest.has_active_holds()` under `bulk_gate.write()` + `manifest` before
     installing the direct-run manifest edit; if a backup hold arrived while runs were being
     written, aborts the WAL-less install with `Err(Error::WriteConflict)` and retires temporary
     run/system files via `BulkFileGuard`.
  3. In the converse ordering (`install_edit` before `hold()`), `bulk_load` holds
     `bulk_gate.write()` across both `install_edit` and `advance_for_bulk_load`, and
     `seal_for_backup()` blocks on `bulk_gate.read()` via `maintenance_section()`, guaranteeing
     `backup_ts >= load_ts` whenever a backup holds the post-bulk-load manifest.

## Tests

- `crates/rizzdb-txn/tests/fast/backup.rs`:
  - `backup_with_bulk_load_between_hold_and_seal`: deterministically triggers `bulk_load` on an
    empty unindexed column-primary table inside `BackupPoint::Held` followed by normal inserts,
    verifying full restore matches `read_at(report.backup_ts)`.
  - `backup_concurrent_with_bulk_load_recovers_exact_snapshot`: 8 rounds of concurrent
    `Engine::backup` and `Engine::bulk_load` (1,000 rows each), verifying every restored backup
    matches `read_at(report.backup_ts)`.

## Outcome

Fixed the `Engine::backup` vs. direct `Engine::bulk_load` durability race without changing lock
order or adding deadlock paths. Verified by a fresh concurrency/durability subagent review (LGTM),
`scripts/check-closeout.py --pre-push` (1,520/1,520 fast-tier tests, fmt, clippy, xtask, records),
`cargo clippy --workspace --lib --bins -- -D warnings`, and
`RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`. No ADR change needed (enforces
existing `ADR-0040` and `ADR-0051` contracts).

