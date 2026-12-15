---
id: ISS-zmk2
title: "ADR: row locks for FOR UPDATE and FOR SHARE"
status: planned
priority: P2
milestone: MS-0036
depends: []
created: 2026-12-15
---

# ISS-zmk2 — ADR: row locks for FOR UPDATE and FOR SHARE

## Goal

The engine has no row locks, so `SELECT ... FOR UPDATE` is unavailable and contention on one row ends in a serialization error. Write the ADR for a lock table in the transaction layer: lock modes, waiting and timeout, deadlock handling, interaction with first-committer-wins ([target architecture](../target-architecture.md) section 4).
