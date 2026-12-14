---
id: ISS-aysw
title: "Validate the SimVfs durability model on real filesystems: LazyFS, kill -9, fsync failure"
status: planned
priority: P1
milestone: MS-0033
depends: []
created: 2026-12-14
---

# ISS-aysw — Validate the SimVfs durability model on real filesystems: LazyFS, kill -9, fsync failure

## Goal

`SimVfs` (ADR-0011) encodes our *assumption* of conservative POSIX durability, and the
weekly crash campaign (`scripts/crash-campaign.py`) runs inside that simulation. Nothing checks
that the assumption matches real filesystems and kernels (ext4/xfs, `fsync` error semantics after
"fsyncgate", directory-entry durability, preallocated WAL files), or that a real
`rizzdb-server` process survives `kill -9` under load.

When this closes: a nightly/weekly job runs `rizzdb-server` on LazyFS (unsynced-data loss on
crash) and kills the process at random points under a write workload, then verifies recovered
state against acknowledged commits; an `fsync`-failure test (e.g. `dm-flakey` or an injected
`StdVfs` error) proves the engine stops or fails safe rather than retrying and reporting
durability; any mismatch between real behavior and `SimVfs` becomes an issue or a `SimVfs`
fidelity fix.
