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

When this closes: the existing `SimExecutor` (`crates/rizzdb-txn/src/executor/sim.rs`, shipped in
`ISS-z1aa`) is expanded into a whole-engine simulator driving the full `rizzdb` engine across row
and column storage, out-of-row `.blb` blobs and GC, segmented bitmap/JSON/FTS indexes, chunked
transactions, row locks, backup, close/reopen, and crash/restart under live `SimVfs` fault
injection (torn writes, I/O/`fsync` errors, `ENOSPC`, bit-rot) with swarm-style randomized fault
and feature mixes per seed; results are checked against `rizzdb-model` (committed state, snapshot
reads, isolation via the existing SI checker); a liveness phase asserts progress after faults are
disabled; targeted `shuttle_` models cover concurrent blob GC vs. snapshots, chunked txn + row
locks, and run-metadata cache eviction; failures print a one-line `RIZZDB_SEED=` reproducer and a
minimized operation log; a short sweep runs in `nightly.yml` and longer sweeps run in a weekly
scheduled workflow. The design leaves a seam for a simulated network so `ISS-0021` replication can
join it.
