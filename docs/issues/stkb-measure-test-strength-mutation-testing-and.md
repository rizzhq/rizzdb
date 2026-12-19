---
id: ISS-stkb
title: "Measure test strength: mutation testing and coverage of recovery and error paths"
status: done
priority: P2
milestone: MS-0033
depends: []
created: 2026-12-14
closed: 2026-12-19
---

# ISS-stkb — Measure test strength: mutation testing and coverage of recovery and error paths

## Goal

We count tests (136k test LOC vs. 184k production LOC) but do not measure how strong they
are. There is no coverage report and no mutation testing, so we cannot tell which recovery and
error-handling branches no test exercises or which code changes no assertion detects.

When this closes: `cargo llvm-cov` reports branch coverage for `rizzdb-log`, `rizzdb-txn`,
`rizzdb-lsm`, `rizzdb-store`, and `rizzdb-exec` spill/recovery paths (fast + diff tiers), with
recovery and error paths listed; `cargo-mutants` runs on those crates (scheduled, not per push)
with surviving mutants triaged into new tests or issues; a baseline of covered branches and mutant
kill rate is recorded for later milestones.

## Outcome

### 1. Branch Coverage Baseline (`cargo +nightly llvm-cov nextest --branch`)

Measured across `fast + diff + suite + lib` (`rizzdb-log`, `rizzdb-lsm`, `rizzdb-store`,
`rizzdb-exec`, `rizzdb-txn`, plus `rizzdb-query` to exercise `rizzdb-exec` spill operators),
summarized via `scripts/test-strength.py coverage-report`:

| Crate | Lines | Regions | Functions | Branches |
| --- | ---: | ---: | ---: | ---: |
| `rizzdb-log` | 92.42% | 91.08% | 90.73% | 79.01% (1,882/2,382) |
| `rizzdb-lsm` | 88.08% | 86.42% | 85.53% | 79.56% (4,341/5,456) |
| `rizzdb-store` | 87.88% | 86.49% | 90.48% | 77.06% (991/1,286) |
| `rizzdb-exec` | 79.76% | 76.51% | 87.55% | 67.21% (3,280/4,880) |
| `rizzdb-txn` | 83.45% | 80.69% | 84.91% | 68.06% (4,578/6,726) |
| **TOTAL** | **85.71%** | **83.61%** | **87.16%** | **72.71% (15,072/20,730)** |

Key recovery, durability, and spill files:
- `crates/rizzdb-log/src/manifest.rs`: 99.17% lines, 95.83% branches (23/24)
- `crates/rizzdb-log/src/checkpoint.rs`: 93.42% lines, 81.07% branches (167/206)
- `crates/rizzdb-log/src/wal.rs`: 90.25% lines, 79.20% branches (396/500)
- `crates/rizzdb-log/src/recovery.rs`: 86.85% lines, 80.65% branches (150/186)
- `crates/rizzdb-log/src/blob.rs`: 83.97% lines, 74.00% branches (74/100)
- `crates/rizzdb-lsm/src/compact.rs`: 96.06% lines, 92.42% branches (183/198)
- `crates/rizzdb-lsm/src/flush.rs`: 87.50% lines, 90.00% branches (27/30)
- `crates/rizzdb-store/src/blobs.rs`: 97.58% lines, 83.33% branches (35/42)
- `crates/rizzdb-store/src/chunked.rs`: 80.25% lines, 60.00% branches (30/50)
- `crates/rizzdb-exec/src/meter.rs`: 81.67% lines, 71.43% branches (10/14)
- `crates/rizzdb-exec/src/spill.rs`: 71.72% lines, 54.00% branches (54/100)
- `crates/rizzdb-txn/src/backup.rs`: 90.12% lines, 73.08% branches (19/26)
- `crates/rizzdb-txn/src/txn/commit.rs`: 88.70% lines, 77.27% branches (187/242)
- `crates/rizzdb-txn/src/txn/spill.rs`: 83.65% lines, 70.20% branches (139/198)
- `crates/rizzdb-txn/src/recovery.rs`: 74.18% lines, 63.96% branches (284/444)
- `crates/rizzdb-txn/src/verify.rs`: 69.44% lines, 55.06% branches (98/178)

### 2. Mutation Testing Baseline & Surviving-Mutant Triage (`cargo-mutants`)

| Crate / File | Baseline Caught/Tested | After Triage | Triage notes |
| --- | ---: | ---: | --- |
| `rizzdb-log/src/manifest.rs` | 75/82 (91.46%) | **77/82 (93.90%)** | Added `legacy_prefix_and_garbage_magic_boundaries` killing 2 real `decode_outcome` magic/version mutants; remaining 5 are 64 MiB `MAX_MANIFEST_LEN` boundary guards. |
| `rizzdb-lsm/src/flush.rs` | 20/39 (51.28%) | 20/39 (51.28%) | All data-correctness mutants killed; survivors are `Debug::fmt`, `FlushJob` work-telemetry counters (`+=` -> `*=`), and step-driver accessors exercised above `rizzdb-lsm`. |
| `rizzdb-store/src/blobs.rs` | 0/60 (0.00%) | **49/60 (81.67%)** | Standalone crate had 0 unit tests for `BlobCatalog` / blob helpers; added `blobs::tests` (`blob_payload_and_size_checks`, `resolve_helpers_materialize_only_requested_blob_slots`, `blob_catalog_tracks_pending_manifested_holds_and_reclamation`). Remaining 11 are 1 GiB `MAX_VALUE_BYTES` guards (7), equivalent `||` invariants (2), defensive bounds check (1), and `>` vs `>=` timestamp boundary (1). |
| `rizzdb-exec/src/meter.rs` | 1/14 (7.14%) | **14/14 (100.00%)** | Added `meter::tests` covering hard/spillable `Meter::charge`, `metered`, `budget_exceeded`, `check`, `check_cancel`, and `Drop` release; 0 surviving mutants. |
| `rizzdb-txn/src/backup.rs` | 21/31 (67.74%) | 21/31 (67.74%) | All durability/export correctness mutants killed; 9/10 survivors are `BackupReport` byte/file telemetry counters and 1 is a defensive `chosen.is_empty()` guard. |
| **Combined (5 crates)** | **117/226 (51.77%)** | **181/226 (80.09%)** | +64 mutants killed by targeted unit tests (32 unviable excluded from denominator). |

### 3. Injected-Defect Audit (`MS-0033` Exit Criterion 3: 10/10 Caught)

Ten realistic, distinct durability, MVCC, LSM compaction, blob-GC, and operator-spill defects were
injected one at a time, verified to compile cleanly, tested within nightly-budget suites, and
reverted cleanly:

1. **D1** (`wal.rs` `sync_inner` omits `file.sync_data()`) — **CAUGHT** (0.018 s) by `stateful_sequence` (`SimVfs::crash`).
2. **D2** (`wal.rs` `sync_for_rollover` skips `sync_force` for untracked chunks) — **CAUGHT** (0.011 s) by `rizzdb-log::suite stateful_recovery`.
3. **D3** (`wal.rs` `note_chunk_committed` omits `max_dep` watermark) — **CAUGHT** (0.027 s) by `stateful_sequence`.
4. **D4** (`wal.rs` `new_segment` skips `vfs.sync_dir()`) — **CAUGHT** (0.019 s) by `rizzdb-log::suite recovery`.
5. **D5** (`conflict.rs` `row_changed_after` returns `false`) — **CAUGHT** (0.029 s) by `rizzdb-txn::diff conflicts`.
6. **D6** (`rizzdb-lsm/src/iter.rs` `e.ts <= at` changed to `<`) — **CAUGHT** (0.025 s) by `stateful_sequence`.
7. **D7** (`rizzdb-lsm/src/compact.rs` `at_base` always `true`, dropping tombstones) — **CAUGHT** (9.017 s) by `rizzdb-bench::fast whole_engine_sim_smoke`.
8. **D8** (`rizzdb-store/src/blobs.rs` `collect_reclaimable` ignores `live_ids`) — **CAUGHT** (0.588 s) by `rizzdb-bench::fast whole_engine_sim_smoke`.
9. **D9** (`rizzdb-exec/src/spill.rs` `SortedRunBuilder::finish` skips `flush_run()`) — **CAUGHT** (0.420 s) by `rizzdb-query::diff spill_oracle`.
10. **D10** (`rizzdb-query/src/budget.rs` `Statement::release` leaks `MemoryManager` reservation) — **CAUGHT** (0.110 s) by `rizzdb-query::fast spill_oracle_smoke`.

### 4. Tooling, Workflow, and Documentation

- Added `scripts/test-strength.py` (`coverage-report`, `mutants-report`) + in-process unit tests in
  `scripts/tests/test_strength_test.py` (passes `scripts/check-scripts.py`).
- Added scheduled weekly workflow `.github/workflows/test-strength-weekly.yml` (branch coverage +
  5-crate sharded `cargo-mutants` artifacts).
- Updated `docs/testing.md` with all current verification layers, suites, scripts, and workflows.

