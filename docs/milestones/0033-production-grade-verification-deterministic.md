---
id: MS-0033
title: "Production-grade verification: deterministic simulation, stateful testing, and continuous fuzzing"
status: active
created: 2026-12-14
---

# MS-0033 — Production-grade verification: deterministic simulation, stateful testing, and continuous fuzzing

## Goal

Move RizzDB's verification of the post-`MS-0041` architecture (`rizzdb-exec`, `rizzdb-store`,
segmented indexes, out-of-row `.blb` blobs, operator spill, `MemoryManager`) from strong per-layer
oracles to production-critical verification practices, before `MS-0025` replication lands:

- **Deterministic whole-engine simulation (`ISS-5twg`):** expand the existing `SimExecutor`
  (`crates/rizzdb-txn/src/executor/sim.rs`, `ISS-z1aa`) into a full-engine simulator covering row
  and column storage, out-of-row `.blb` + GC, segmented bitmap/JSON/FTS indexes, chunked
  transactions + row locks, `SimVfs` fault injection during execution, `rizzdb-model` oracle,
  liveness checks after faults stop, minimal failing operation logs, and targeted `shuttle_`
  concurrency models for blob GC, chunked txns, and metadata cache eviction.
- **Spill-equivalence & `MemoryManager` differential oracle (`ISS-zk20`):** verify that randomized
  SQL queries (`ORDER BY`, `GROUP BY`, `DISTINCT`, `JOIN`, wide rows, blobs) produce identical
  results under generous in-memory vs. tight spill-forcing budgets with zero leaked spill files or
  memory reservations.
- **Stateful and metamorphic testing (`ISS-fv1n`):** shrinking operation-sequence tests with
  crash/reopen and Pebble-style configuration-permutation metamorphic tests covering memtable/run
  sizes, blob thresholds, cache shares, spill budgets, row/column storage, and sync modes.
- **Continuous fuzzing & missing format coverage (`ISS-m21t`):** add fuzz targets for `.blb`
  out-of-row blobs and operator/write-set spill formats, enrich manifest seeds with index segments
  and blobs, add a structure-aware SQL fuzz target via `arbitrary`, and run scheduled sharded
  coverage-guided fuzzing in GitHub Actions with corpus minimization and crash triage.
- **Reality check of the fault model (`ISS-aysw`):** LazyFS, `kill -9` of a real server, and
  `fsync`-failure semantics on real filesystems.
- **Hostile environments and self-verification (`ISS-cc21`, `ISS-spb0`):** allocation failure, fd
  exhaustion, slow I/O, clock jumps; read-only online `verify` and background scrub over manifest,
  `.run`, segmented indexes, `.blb` blobs, and PK ordered unique indexes.
- **Test strength and sanitizers (`ISS-stkb`, `ISS-pgq2`):** `cargo llvm-cov` branch coverage and
  `cargo-mutants` across `rizzdb-log`, `rizzdb-txn`, `rizzdb-lsm`, `rizzdb-store`, and
  `rizzdb-exec` spill/recovery paths; ASan and TSan builds in `nightly.yml` (production crates
  already enforce 0 `unsafe` via `ADR-0028`).

## Exit criteria

1. **Whole-engine simulator (`ISS-5twg`):** The whole-engine simulator runs >= 1M operations per
   nightly sweep and >= 10M per weekly scheduled GH Actions sweep with 0 unexplained failures; every
   failure reproduces from one `RIZZDB_SEED=`.
2. **Spill-equivalence & `MemoryManager` oracle (`ISS-zk20`):** Spill-equivalence differential
   oracle passes uncapped in `nightly.yml` with 0 result mismatches, 0 leaked spill files, and 0
   leaked `MemoryManager` reservations.
3. **Stateful, metamorphic, and injected-defect check (`ISS-fv1n`, `ISS-5twg`, `ISS-zk20`):**
   >= 8 of 10 deliberately seeded durability/MVCC/spill bugs are caught by the simulator, stateful,
   or spill-equivalence tests within the nightly budget.
4. **Continuous fuzzing (`ISS-m21t`):** All fuzz targets (including `.blb`, spill, enriched
   manifest, and structure-aware SQL) run in scheduled weekly sharded coverage-guided fuzzing with
   0 open crashes.
5. **Real-filesystem crash validation (`ISS-aysw`):** 0 lost acknowledged commits across >= 1,000
   LazyFS/`kill -9` cycles, with documented `fsync`-failure behavior.
6. **Hostile environments & online verification (`ISS-cc21`, `ISS-spb0`):** Hostile-environment
   fault tests pass deterministically, and online read-only `verify` + background scrub detect
   seeded corruption across manifest, `.run`, segmented indexes, `.blb`, and PK unique indexes
   with 0 false positives.
7. **Test strength & sanitizers (`ISS-stkb`, `ISS-pgq2`):** Mutation kill rate and branch coverage
   of `rizzdb-log`, `rizzdb-txn`, `rizzdb-lsm`, `rizzdb-store`, and `rizzdb-exec` spill/recovery
   recorded as a baseline with surviving recovery mutants triaged; ASan and TSan jobs green in
   `nightly.yml`.

## Protocol

- Every issue closes through `scripts/check-closeout.py --pre-push`, push to `main`, and
  background `scripts/watch-ci.py` (plus `scripts/check-scripts.py` whenever `scripts/` changes,
  and `--differentials` / `--cfg shuttle` / sanitizer verification where applicable).
- Any real engine defect surfaced by a new oracle or fuzzer is fixed with a minimized deterministic
  regression test before closing the issue (or filed as `P0` if structural).
- At milestone close, transition to `in-review` and run full hosted `nightly.yml` on the closing
  commit (watched with `scripts/watch-ci.py --workflow nightly.yml`).

## Scope

In: the nine issues above (`ISS-5twg`, `ISS-zk20`, `ISS-fv1n`, `ISS-m21t`, `ISS-aysw`, `ISS-cc21`,
`ISS-spb0`, `ISS-stkb`, `ISS-pgq2`), workflow wiring, `docs/testing.md` updates, and `ADR-0011`
amendment. Out: `ISS-hktr` (Hegel pilot, deferred to P3 backlog), replication protocol model
checking (`MS-0025` / `ISS-0021`), format upgrade tests (`ISS-t5ag`), Jepsen-style multi-node
testing, and paid cloud fuzzing/Antithesis engagements.
