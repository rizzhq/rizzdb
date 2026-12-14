---
id: ISS-5twg
title: "Whole-engine deterministic simulator with model oracle, fault injection, and liveness checks"
status: planned
priority: P1
milestone: MS-0033
depends: [ISS-z1aa]
created: 2026-12-14
---

# ISS-5twg — Whole-engine deterministic simulator with model oracle, fault injection, and liveness checks

## Goal

Our randomized tests each cover one layer (WAL recovery, MVCC histories, storage
differentials, crash loops) with fixed workloads. Production-grade systems (FoundationDB
simulation, TigerBeetle VOPR) instead run the *whole* engine under one seed for long
randomized histories with aggressive fault injection, check every result against a model, and
also check liveness (the system always makes progress after faults stop). RizzDB has no such
harness, and `MS-0025` replication will need one before its protocol code lands.

When this closes: a `rizzdb-sim` harness (test-only, behind `testing`) drives the full engine
(`rizzdb` facade, all storage modes, background maintenance on the `ISS-z1aa` executor) with a
seeded workload generator (DDL, DML, multi-statement transactions, backup, close/reopen,
crash/restart) under `SimVfs` faults (torn writes, I/O/`fsync` errors, `ENOSPC`, bit-rot) and
swarm-style randomized fault/feature mixes per seed; results are checked against
`rizzdb-model` (committed state, snapshot reads, isolation via the existing SI checker), a
liveness phase asserts progress after faults are disabled, failures print a one-line
`RIZZDB_SEED=` reproducer and a minimized operation log, a short sweep runs in `nightly.yml`, and
long sweeps run on the dedicated bench host. The design leaves a seam for a simulated network so
`ISS-0021` replication can join it.
