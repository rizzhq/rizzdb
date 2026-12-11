---
id: ISS-t4bf
title: "Fix lost commit after failed bulk_load manifest sync and add SimVfs sync-survived fault"
status: planned
priority: P0
milestone: MS-0021
depends: []
created: 2026-12-11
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
