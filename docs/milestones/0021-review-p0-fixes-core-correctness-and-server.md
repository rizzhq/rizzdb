---
id: MS-0021
title: "Review P0 fixes, core correctness and server hardening"
status: planned
created: 2026-12-11
---

# MS-0021 — Review P0 fixes, core correctness and server hardening

## Goal

Close every reproduced P0 data-safety, liveness, panic, and security defect identified in the
2026-12-11 independent evaluation ([2026-12-11-claude.md](../reviews/2026-12-11-claude.md)) and
harden `rizzdb-server` before expanding SQL breadth or deploying a production hosted cluster:

- Fix lost acknowledged commit after failed `bulk_load` manifest sync + add `SimVfs`
  "sync failed, data survived" fault (`ISS-t4bf`);
- Fix `DROP INDEX` vs. background compaction task panic, missing-WAL silent open, and backup CRC
  verification (`ISS-rsef`);
- Fix row-storage two-column `GROUP BY` panic and column-storage nullable `LIKE` 512-row rank
  panic (`ISS-0zdm`);
- Harden demo admin API auth/bounds and `rizzdb-server` security (SCRAM-SHA-256, random
  authenticated cancel key, default connection/memory/timeout limits, HTTP concurrency hygiene)
  (`ISS-d3zt`);
- Exact `DECIMAL` literal parsing, statement-level transaction atomicity, and reliable
  `statement_timeout` sampling (`ISS-njcv`);
- Move compaction/CRC mutation killers to the push gate, widen SQL differentials past 512/4,096
  rows with flushes/updates, and fix doc/claim drift (`ISS-57jg`).

Exit criteria and a protocol are set with the user before the milestone becomes active.
