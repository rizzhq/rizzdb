---
id: ISS-t4bf
title: "Fix lost commit after failed bulk_load manifest sync and add SimVfs sync-survived fault"
status: done
priority: P0
milestone: MS-0021
depends: []
created: 2026-12-11
adrs: [ADR-0051]
closed: 2026-12-11
---

# ISS-t4bf — Fix lost commit after failed bulk_load manifest sync and add SimVfs sync-survived fault

## Goal

Reproduced P0 data-safety defect from [2026-12-11-claude.md](../reviews/2026-12-11-claude.md)
(Finding 1): when `manifest.install_edit` fails on `sync_data` during direct `bulk_load`, the
checkpointer restores in-memory manifest state and returns `Err` without poisoning the engine. If
the manifest frame actually persisted on disk, the next ordinary commit reuses `load_ts` and is
silently lost after restart while the "failed" bulk-load rows appear.

Poison the engine (or force a durable manifest roll) whenever a non-replayable manifest edit has an
ambiguous sync outcome, make `bulk_load` explicitly report/guarantee atomicity, and add a
"sync failed, data survived" fault mode to `SimVfs` with a regression test.

## Outcome

Delivered as specified (amending `ADR-0051`):

1. **Poison on failed non-replayable manifest install (`crates/rizzdb-txn/src/bulk_load.rs`):**
   when `manifest.install_edit` returns an error during direct `bulk_load`, any stranded run/system
   files are kept unretired while deletions are suspended, the manifest mutex and rank guard are
   dropped, and `self.poison()` is called so no subsequent ordinary commit can reuse `load_ts` and
   be silently lost on recovery.
2. **Explicit bulk-load atomicity policy and path reporting (`crates/rizzdb-txn/src/bulk_load.rs`,
   `crates/rizzdb-txn/src/lib.rs`, `crates/rizzdb/src/lib.rs`):** added `BulkLoadMode`
   (`BestEffort`, `DirectOnly`), `BulkLoadPath` (`DirectAtomic`, `BatchedNonAtomic`),
   `BulkLoadReport`, and `bulk_load_with_mode` on `Engine` and `Database`; updated `bulk_load` docs
   and amended `ADR-0051`.
3. **`SimVfs` "sync failed, data survived" fault mode (`crates/rizzdb-log/src/sim.rs`):** added
   `SimVfs::fail_syncs_survived` and `SimVfs::fail_syncs_survived_matching`, persisting written
   bytes and pending directory ops to durable state while still returning `Error::Io`.
4. **Tests & review:** added `sync_failed_data_survived_persists_bytes_across_crash` (`rizzdb-log`),
   `bulk_load_manifest_sync_survived_poisons_and_prevents_lost_commit` (covering `append_frame` and
   `roll` plus crash and clean `close()` reopen), and
   `bulk_load_with_mode_reports_path_and_enforces_direct_only` (`rizzdb-txn`). Fresh independent
   durability/concurrency subagent review found 0 P0/P1 defects; its 4 minor doc/error-code/test
   nits were applied.

Gate: local `scripts/check-closeout.py --fast` (1,374/1,374 `ci` nextest tests) + final
`scripts/check-closeout.py --pre-push` passed; hosted CI watched on push.
Friction / suggestions: none.

