---
id: MS-0033
title: "Production-grade verification: deterministic simulation, stateful testing, and continuous fuzzing"
status: done
created: 2026-12-14
closed: 2026-12-20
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

## Outcome

All 9/9 issues (`ISS-zk20`, `ISS-fv1n`, `ISS-5twg`, `ISS-cc21`, `ISS-spb0`, `ISS-m21t`, `ISS-aysw`,
`ISS-pgq2`, `ISS-stkb`) are closed, and full hosted `nightly.yml` passed **18/18 jobs green** on
closing commit `7d8bbf0` (run `50546916568`: `full`, `lsm-tiny`, `storage-column`, `differentials`,
`sim`, `sanitizers-asan`, `sanitizers-tsan`, `miri`, `fuzz-smoke`, `real-fs-crash`, `ltm-oracle`,
`blackbox`, `pg-drivers`, `pg-compat`, `orm-compat`, `macos-smoke`, `build-artifacts`, plus skipped
`macos-smoke-retry`).

### Exit Criteria Verdicts

1. **Whole-engine simulator (`ISS-5twg`) — `MET`:** `nightly.yml` `sim` ran `>= 1M` operations
   (10 seeds × 100,000 ops) and passed in 3m06s (run `50546916568`) with 0 unexplained failures;
   `.github/workflows/sim-weekly.yml` runs `>= 10M` operations weekly (`100` seeds × `100,000`
   ops); every failure prints a single `RIZZDB_SEED=` reproducer and delta-debugged minimal op log.
2. **Spill-equivalence & `MemoryManager` oracle (`ISS-zk20`) — `MET`:** Uncapped `spill_oracle`
   passed across `differentials`, `full`, `lsm-tiny`, and `storage-column` in `nightly.yml`
   (`50546916568`) with 0 result mismatches, 0 leaked spill files, and 0 leaked `MemoryManager`
   reservations.
3. **Stateful, metamorphic, and injected-defect check (`ISS-fv1n`, `ISS-5twg`, `ISS-zk20`) — `MET`:**
   Shrinking `proptest` stateful suites (`stateful_sequence`, `stateful_recovery`) and Pebble-style
   configuration-permutation `metamorphic` tests pass across LSM and Column storage; **10/10**
   (`>= 8/10` required) deliberately seeded durability, MVCC, LSM compaction, blob-GC, and
   operator-spill defects compiled cleanly and were caught within nightly budget (`ISS-stkb`).
4. **Continuous fuzzing (`ISS-m21t`) — `MET`:** All 12 `cargo-fuzz` targets (including new
   `blob_decoder`, `spill_decoder`, enriched `manifest_decoder`, and `sql_structured`) pass in
   `nightly.yml` `fuzz-smoke` (`50546916568`) and run in scheduled weekly sharded
   `.github/workflows/fuzz-weekly.yml` with `cargo fuzz cmin` and `llvm-cov` reports, with 0 open
   crashes.
5. **Real-filesystem crash validation (`ISS-aysw`) — `MET`:** `nightly.yml` `real-fs-crash`
   (`50546916568`) passed **1,000 real `SIGKILL` cycles** (800 row + 200 column) plus **100 real
   LazyFS unsynced-cache-drop cycles** with **0 lost acknowledged commits** and clean
   `rizzdb-server verify --json`; `fsync`/`sync_dir` failure semantics are tested in
   `real_fs_durability.rs` and documented in `ADR-0011` amendment.
6. **Hostile environments & online verification (`ISS-cc21`, `ISS-spb0`) — `MET`:** Deterministic
   `hostile_env.rs` fault tests (bounded allocation failure, `EMFILE`, slow I/O, clock jumps) and
   read-only online `Database::verify`, `rizzdb-server verify --data <dir> [--json]`, pgwire
   `VERIFY [DATABASE]`, and opt-in background scrub (`ADR-0092`) detect seeded corruption across
   manifest, WAL, `.run`, segmented indexes, `.blb`, and PK unique indexes with 0 false positives.
7. **Test strength & sanitizers (`ISS-stkb`, `ISS-pgq2`) — `MET`:** Branch coverage (`85.71%`
   lines / `72.71%` branches across `rizzdb-{log,lsm,store,exec,txn}`) and mutation kill rate
   (`51.77% -> 80.09%` after triaging surviving mutants into new unit tests) recorded as a baseline
   with scheduled weekly `.github/workflows/test-strength-weekly.yml`; `sanitizers-asan` (4m48s),
   `sanitizers-tsan` (6m14s), and `miri` (1m01s) all passed green in `nightly.yml` (`50546916568`).

### Real Engine Defects Surfaced and Fixed During `MS-0033`

- **Chunked WAL rollover cleanup race (`ISS-pgq2`, surfaced by TSan + `stateful_sequence`):**
  `SegmentList::covered` deleted a `KIND_TXN_CHUNK`-bearing segment before its rolled-over
  `KIND_TXN_COMMIT` was covered by the manifest; fixed with per-segment chunk dependency pins in
  `SegmentList` and `recovery::finish`.
- **Staged `.blb` partial-write corruption (`MS-0033` nightly closeout, surfaced by `sim` seed
  1118 in 5 minimized ops):** A mid-record I/O error in `BlobFileWriter::append_blob` left the
  broken writer active in `StagedBlobs` with a skewed offset; fixed by poisoning `BlobFileWriter`
  on write error and discarding/tainting failed staged writers in `StagedBlobs`.
- **Online `verify_no_orphans` false positive under real-FS restarts (`ISS-aysw`, surfaced at
  `SIGKILL` cycle 500):** `manifest.next_file_id` is the lease ceiling, not the session floor;
  fixed via `Checkpointer::session_first_id()` and post-listing manifest refresh.
- **Spill decoder OOM bomb (`ISS-m21t`, surfaced by `spill_decoder`):** `SpillReader::next_row`
  reserved `row_count` before bounding against `payload.len() / 4`; fixed with upfront bound check
  and committed corpus seed.
- **Three hostile-environment fault bugs (`ISS-cc21`):** Chunked WAL chunk failure poisoning,
  write-set spill I/O failure leaving failed DML visible, and `EMFILE` / slow-I/O recovery edge
  cases.

## Retrospective

- **What worked best:** Every new verification layer immediately earned its keep by catching real
  engine defects that unit tests had missed — TSan + shrinking stateful `proptest` caught the
  chunked-WAL rollover deletion bug, the whole-engine simulator caught and delta-debugged the
  `.blb` partial-write offset corruption down to 5 operations, the 1,000-cycle `SIGKILL` campaign
  caught the online orphan-verifier race at cycle 500, and `cargo-mutants` exposed two modules
  (`rizzdb-store/src/blobs.rs` at `0%` and `rizzdb-exec/src/meter.rs` at `7%`) with high line
  coverage from downstream crates but almost zero direct crate-level assertions.
- **What caused avoidable friction:** Most CI round-trips came from checks that only run in
  downstream or nightly workflows (`--release` `Deploy demo` builds, `nightly.yml` `--archive-file`
  `NEXTEST_BIN_EXE_*` binary resolution, `.github/workflows/*.yml` YAML syntax, and `ubuntu-latest`
  CMake 4.2 + LazyFS mount readiness). All 6 friction items are captured in `docs/suggestions.md`
  for triage at milestone close.

