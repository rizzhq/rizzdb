---
id: ISS-8ytk
title: "Continuous WAL archiving and Point-in-Time Recovery (PITR)"
status: planned
priority: P1
milestone: MS-0025
depends: []
created: 2026-12-11
---

# ISS-8ytk — Continuous WAL archiving and Point-in-Time Recovery (PITR)

## Goal

Online snapshots (`BACKUP TO`) recover only to the exact backup timestamp; production cloud
deployments need recovery to an arbitrary commit timestamp or LSN ([positioning.md](../positioning.md)).

Implement continuous WAL segment archiving on top of online base backups and a Point-in-Time
Recovery (PITR) restore workflow (`restore-pitr --base ... --wal-archive ... --target-lsn/--target-time`),
verified with crash/truncation tests and deterministic state checks against pre-fault snapshots.

Per Astra's 2026-12-12 assessment ([2026-12-12-astra.md](../reviews/2026-12-12-astra.md)), also
demonstrate and measure:
- Restoring a base backup + archived WAL onto a clean separate host/directory with zero shared
  local state;
- Measured recovery window (RPO/RTO) under active writes and online backup;
- Durability and clean PITR recovery under sustained compaction pressure across row, column,
  ordered, bitmap, JSON, and FTS derived components.
