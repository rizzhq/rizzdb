---
id: ISS-4vcv
title: "BACKUP TO acknowledges a backup that cannot be opened when a chunked commit spans WAL segments"
status: planned
priority: P0
depends: []
created: 2026-12-21
---

# ISS-4vcv — BACKUP TO acknowledges a backup that cannot be opened when a chunked commit spans WAL segments

## Goal

Reported as finding 2 of the [2026-12-21 review](../reviews/2026-12-21-claude.md).

`crates/rizzdb-txn/src/backup.rs:168-180` starts the WAL export at the segment holding
`held.min_replay_from + 1`. The chunks of a chunked commit (ADR-0081) can sit in older segments
that the source keeps alive through a `WalHold`; the backup does not export them. `BACKUP TO`
reports success, and opening the backup fails with
`chunked commit 610 (txn 312) expected 10 chunks, found 2` while the source directory still
verifies clean. Trigger: a ~30 MiB `COPY` spanning a WAL segment rollover, concurrent
checkpoints, and a backup taken before the next checkpoint covers the `COPY`. ADR-0081 states
that backup must group chunks by transaction id; `backup.rs` never mentions chunks.

Reproducer: [`DUR-backup-chunked-copy.py`](../reviews/2026-12-21-claude/DUR-backup-chunked-copy.py)
(output in [`DUR-backup-chunked-copy.txt`](../reviews/2026-12-21-claude/DUR-backup-chunked-copy.txt)).

When this closes: every acknowledged backup opens and verifies, the export includes every WAL
segment a pinned chunked commit needs, the backup is opened read-only and validated before it is
acknowledged, and a regression test takes backups concurrently with chunked commits and
checkpoints.
