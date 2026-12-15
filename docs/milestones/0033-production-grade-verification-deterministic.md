---
id: MS-0033
title: "Production-grade verification: deterministic simulation, stateful testing, and continuous fuzzing"
status: planned
created: 2026-12-14
---

# MS-0033 — Production-grade verification: deterministic simulation, stateful testing, and continuous fuzzing

## Goal

Move RizzDB's verification from strong per-layer oracles to the practices production-critical
systems rely on (FoundationDB/TigerBeetle deterministic simulation, Pebble metamorphic testing,
S3 ShardStore model-based conformance, SQLite fault and coverage discipline, continuous fuzzing),
and do it before `MS-0025` replication so new protocol code lands inside a simulator rather than
being retrofitted. Gaps closed, by priority:

- **Deterministic simulation (`ISS-5twg`; `ISS-z1aa` moved to `MS-0037`):** build the seeded executor ADR-0011
  promised but never shipped, then a whole-engine simulator with a workload generator, fault
  injection, `rizzdb-model` oracle, liveness checks, and one-line seed reproduction.
- **Stateful and metamorphic testing (`ISS-fv1n`, `ISS-hktr`):** shrinking operation-sequence tests
  with crash/reopen, the same sequences across randomized engine configurations, and a bounded
  Hegel pilot against `proptest` ending in an adopt/reject ADR.
- **Continuous fuzzing (`ISS-m21t`):** replace the 5 s/target smoke-only practice with persistent
  coverage-guided campaigns and a structure-aware SQL target.
- **Reality check of the fault model (`ISS-aysw`):** LazyFS, `kill -9` of a real server, and
  `fsync`-failure semantics on real filesystems.
- **Test strength and memory safety (`ISS-stkb`, `ISS-pgq2`):** coverage and mutation testing on
  the durability crates; Miri, sanitizers, and Kani decoder-bound proofs.
- **Hostile environments and self-verification (`ISS-cc21`, `ISS-spb0`):** allocation failure, fd
  exhaustion, slow I/O, clock jumps; an online `verify` command and background scrub.

## Exit criteria

To be finalized with the user before activating `MS-0033`. Draft proposal:

- The simulator runs the full engine for >= 1M operations per nightly sweep and >= 100M per weekly
  bench-host sweep, with 0 unexplained failures; every failure reproduces from one `RIZZDB_SEED=`.
- Injected-defect check: >= 8 of 10 deliberately seeded durability/MVCC bugs (e.g. skipped
  directory `fsync`, off-by-one snapshot visibility, lost compaction tombstone) are caught by the
  simulator or stateful tests within the nightly budget.
- Every fuzz target accumulates >= 24 CPU-hours of coverage-guided fuzzing with 0 open crashes.
- Real-filesystem crash job: 0 lost acknowledged commits across >= 1,000 LazyFS/`kill -9` cycles.
- Mutation kill rate and branch coverage of `rizzdb-log`/`rizzdb-txn`/`rizzdb-lsm` recorded as a
  baseline, with every surviving mutant on a recovery path triaged.
- Hegel ADR recorded (adopt, keep piloting, or reject) with measured comparison.

## Scope

In: the ten issues above, `nightly.yml`/weekly workflow wiring, `docs/testing.md` updates, and
ADR-0011 amendment. Out (stay in `MS-0025`): replication protocol model checking (TLA+/Stateright
for `ISS-0021`), format compatibility and upgrade tests (`ISS-t5ag`), Jepsen-style multi-node
testing, and any Antithesis engagement (a spending decision for the user).
