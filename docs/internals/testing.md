# Testing & Verification Guide

Database bugs—silent data loss after crashes, compaction corruption, isolation anomalies,
storage/index divergence, and wire mismatches—require deterministic simulation and independent
oracles alongside ordinary unit tests.

## 1. Core Principles

1. **Deterministic seams first:** Subsystem and recovery tests run over in-memory `SimVfs` +
   `SimClock` with `RIZZDB_SEED=<seed>` so torn writes, crash-at-every-op, and I/O faults run in
   milliseconds and reproduce from one printed seed.
2. **Independent oracles:** Cross-check against a sequential reference model (`tests/model`),
   across storage layouts (`reference` / `lsm` / `column`), across query equivalences (SQLancer
   TLP/NoREC/DQE), and against live PostgreSQL 19 and real ORMs.
3. **Two-speed CI:** Fast push CI (`ci.yml`) runs in `dev` (`debug = 0`) with bounded seeds and
   5 s `nextest` timeouts. Heavy sweeps, sanitizers, real-FS crashes, fuzzing, and full PG/ORM
   matrices run in `nightly.yml` and weekly workflows.
4. **Strict feature isolation:** Fault hooks, type/value agreement checks, and storage overrides
   (`RIZZDB_STORAGE`, `RIZZDB_LSM_TINY`) stay behind `testing` / `verify` Cargo features so
   production and benchmark binaries never compile test hooks.

## 2. Testing Tiers & CI Cadence

Tests are split into speed- and depth-bounded tiers so local iteration stays instant while
expensive exhaustive sweeps run automatically on schedule:

| Tier & Cadence | Where It Runs | Profile & Bounds | What Runs |
| --- | --- | --- | --- |
| **Tier 0 — Local Iteration** | Developer / devbox (`cargo nextest run -p <crate> --profile ci`) | `dev` (`debug = 0`), per-test `5 s` timeout | Unit tests (`src/`), grouped `tests/fast/` & `tests/suite/`, `cargo clippy`, `cargo xtask`. |
| **Tier 1 — Push Gate** | Every push to `main` (`ci.yml`, `records.yml`, `scripts.yml`; locally via `scripts/check-closeout.py --pre-push`) | `dev`, `PROPTEST_CASES=32`, `RIZZDB_SEED_CAP=1`, `5 s` timeout | `cargo fmt`, `clippy --all-targets` & `--lib --bins`, `xtask check-disallowed`, `xtask count-lines`, `xtask health --check`, `cargo doc`, `experimental/` check, `records.py check`, fast/suite/SLT tests, `roaring_calibration`, `tls_calibration`, `alloc_telemetry`, `shuttle_` (`rizzdb-txn`), `--cfg loom` type-check, and live PG 19 + SQLAlchemy/psycopg smoke (`compat-smoke.py`). |
| **Tier 2 — Pre-Nightly & Differentials** | Local deeper check (`check-closeout.py --pre-nightly` / `--differentials`) & daily `nightly.yml` | `release-checked` (optimized + `debug_assertions`) & `[profile.differentials]`, uncapped seeds | `tests/slow/`, `tests/diff/` (`sql_oracle`, `spill_oracle`), `RIZZDB_STORAGE=column`, `RIZZDB_LSM_TINY=1`, `drift_oracle`, `alloc_telemetry`, `resource-cap` hostile SQL oracle. |
| **Tier 3 — Daily Deep Verification** | Scheduled daily (`nightly.yml`, `crash-campaign.yml`) & on-demand `workflow_dispatch` | `release` / `release-checked`, uncapped seeds, rotating seed windows | Full `nextest` matrix, `loom_` models (`core`/`log`/`store`/`txn`/`lsm`/`index`), `shuttle_`, `ltm-oracle` (larger-than-memory spill), `fuzz-smoke.py`, 1M-op whole-engine `sim`, daily rotating crash campaign (`crash-campaign.yml`), `real-fs-crash.py` (`SIGKILL` + `LazyFS`), `ASan`/`LSan`, `TSan`, `Miri`, full PG 19 compatibility (`pg_regress`, SQLancer, SQLsmith, Hermitage/Elle, `pg_isolation`), `verify-blackbox.py`, drivers & full ORM matrix. |
| **Tier 4 — Weekly Campaigns & Cross-OS** | Scheduled weekly (`sim-weekly.yml`, `fuzz-weekly.yml`, `test-strength-weekly.yml`, `macos-smoke.yml`) | Rotating non-overlapping seed windows, multi-minute fuzz shards, nightly Rust for coverage | `>= 10M`-op weekly whole-engine simulation (`sim-weekly.yml`), sharded deep `cargo-fuzz` (`fuzz-weekly.yml`), branch coverage (`llvm-cov --branch`) and targeted mutation testing (`cargo-mutants` in `test-strength-weekly.yml`), and macOS/BSD POSIX smoke (`macos-smoke.yml`). |

## 3. Tools & Oracles Explained

Each tool targets a distinct failure class that ordinary unit tests miss:

### Deterministic Simulation & Real-FS Crash Testing

- **`SimVfs` & `SimClock` (`rizzdb-log`):** In-memory virtual filesystem and deterministic clock.
  Injects torn writes, dropped unsynced writes, `ENOSPC`, `EIO`, and crash-at-every-operation
  faults in milliseconds, reproducing any failure from a single `RIZZDB_SEED`.
- **Whole-engine simulator (`rizzdb-experiment sim`):** Drives randomized multi-client DDL/DML,
  checkpoints, compactions, flushes, and simulated crashes against an independent sequential model
  (`tests/model`) to prove zero lost committed writes and intact indexes (`1M` ops nightly, `10M`
  ops weekly).
- **Crash campaign (`crash-campaign.yml`):** Daily multi-seed crash sweep across row/column
  storage and fault configurations over rotating non-overlapping seed windows.
- **`real-fs-crash.py` (`SIGKILL` + `LazyFS`):** Complements `SimVfs` by testing real Linux
  syscalls and page-cache durability: sends real `SIGKILL` signals to `rizzdb-server` and runs
  over **LazyFS** (a FUSE filesystem that explicitly drops un-`fsync`ed writes on crash) to catch
  missing `fsync`/directory-sync bugs that in-memory simulations could miss.
- **`verify_scrub` & `hostile_env`:** Exercises online/offline `VERIFY` and background scrubbing
  under bit-rot, truncated files, `EMFILE`, and `ENOSPC`, verifying corruption detection without
  misclassifying transient I/O errors as corruption.

### Concurrency & Memory-Safety Verifiers

- **`Loom` (`--cfg loom`):** Exhaustive concurrency model checker for small lock-free/atomic
  state machines (such as `MemoryManager`, lock primitives, and commit-flag protocols). Explores
  every legal atomic memory-ordering interleaving under the C++11/Rust memory model; uses
  `LoomVfs`, never `SimVfs`.
- **`Shuttle` + `SimExecutor` (`--cfg shuttle`):** Randomized concurrency scheduler (PCT
  algorithm) that scales to full multi-threaded `EngineInner` transactions over `SimVfs` to catch
  races, livelocks, and deadlocks that exhaustive `Loom` cannot reach.
- **`ASan` / `LSan` / `TSan`:** Compiler sanitizers run nightly to catch out-of-bounds memory
  accesses, leaks, and low-level data races at native speed.
- **`Miri`:** Rust's abstract-machine interpreter run nightly over unsafe/low-level modules (such
  as `crates/rizzdb-core/src/memory/alloc.rs`) to detect undefined behavior, aliasing violations
  (Stacked/Tree Borrows), and uninitialized reads.

### SQL & Transaction Correctness Oracles

- **Reference model (`tests/model`) & multi-storage differentials (`RIZZDB_STORAGE=column`,
  `RIZZDB_LSM_TINY=1`):** Compares `Row` (LSM), `Column`, and `ScanOnly` execution paths against a
  simple in-memory reference model; `RIZZDB_LSM_TINY=1` forces tiny memtables/runs so flush,
  compaction, and multi-level merge bugs trigger on small datasets.
- **`SLT` (`rizzdb-query/tests/slt/`) & `pg_regress` (`verify-pg-compat.py`):** Large curated SQL
  conformance suites verifying standard SQL and PostgreSQL 19 behavior (types, casts, NULL/3VL,
  joins, aggregates, windows, CTEs, DDL).
- **`sql_oracle_harness` (`tests/diff/sql_oracle.rs`):** Seed-driven randomized differential
  oracle checking `RizzRow`, `RizzColumn`, `ScanOnlyReader`, and SQLite 3 across memtables,
  checkpoints, `ALTER TABLE`, secondary indexes, and compaction, plus adversarial never-panics
  sweeps.
- **SQLancer (`NoREC` / `DQE` / `TLP`) & SQLsmith (`scripts/sqlancer_oracles.py`):**
  - *NoREC (Non-optimizing Reference Engine Construction):* compares an optimized filtered query
    against a full-scan expression rewrite to catch index/predicate-pushdown bugs.
  - *TLP (Ternary Logic Partitioning):* splits a query into `WHERE p`, `WHERE NOT p`, and
    `WHERE p IS NULL` and checks that their union matches the unfiltered table.
  - *DQE (Differential Query Execution):* checks that `SELECT`, `UPDATE`, and `DELETE` evaluate
    the same predicate identically.
  - *SQLsmith:* generates random complex SQL ASTs and compares results and `SQLSTATE` errors
    differentially against live PostgreSQL 19.
- **Hermitage / Elle & `pg_isolation`:** Verifies MVCC Snapshot Isolation anomalies (dirty/lost
  updates, write skew boundaries, phantom reads, concurrent DDL/DML schedules) against PostgreSQL
  isolation expectations.
- **Real drivers & ORMs (`test-pg-drivers.py`, `verify-orm-compat.py`, `verify-blackbox.py`):**
  Exercises `pgwire`, SCRAM-SHA-256, TLS, `COPY`, prepared statements, and real client libraries
  (`psql`, `psycopg`, `sqlx`, SQLAlchemy, Drizzle) plus black-box process/OS fault handling.

### Memory, Spill & Resource-Bound Oracles

- **`CountingAlloc` & `QueryAllocScope` (`rizzdb-core`):** Generic `GlobalAlloc` wrapper with
  exact live/peak tracking, an optional one-shot hard cap (`set_cap`), and batched per-query
  telemetry (`alloc_telemetry`).
- **Drift Oracle (`rizzdb-bench::drift_oracle`):** Runs core `O(N)` workloads at scale `N` and
  `4N` across every `DataType` under `CountingAlloc`, asserting `delta_tracked >= 0.75 * delta_actual`
  and zero post-drop leaks so untracked allocations fail deterministically.
- **Calibration suites (`roaring_calibration`, `tls_calibration`):** Verify that wrapped
  third-party crates (`roaring`, `rustls`) stay within their calibrated memory-accounting models
  under `CountingAlloc`.
- **`spill_oracle_harness` & `ltm-oracle`:** Compare tight-budget spilled execution (sorts, hash
  joins, hash aggregates, window functions, `PreAggJoin`, recursive CTEs) against unconstrained
  in-memory results, verifying exact row equivalence and zero leaked `MemoryManager` reservations;
  `ltm-oracle` exercises datasets many times larger than the configured RAM budget.
- **Resource-cap oracle (`rizzdb-bench/tests/resource/`):** Runs generated hostile SQL under
  strict memory and time ceilings to catch algorithmic blowups and OOM traps.

### Fuzzing, Static Guardrails & Test Strength

- **`cargo-fuzz` (`fuzz/`, `fuzz-smoke.py`, `fuzz-weekly.yml`):** Coverage-guided libFuzzer
  targets with committed corpora across SQL, `pgwire`, `core` parsers, WAL, manifest, `.run`,
  `.seg`, `.blb`, and spill decoders — proving panic- and OOM-free handling of arbitrary untrusted
  bytes.
- **Static guardrails (`cargo xtask check-disallowed`, `cargo xtask health --check`):** AST- and
  token-level CI gates enforcing `unsafe` confinement, deterministic seams (no ambient `std::fs`,
  clocks, or `std::sync` locks), `ADR-0113` memory-accounting rules, crate dependency direction,
  and structural health ratchets (`docs/project/health-baseline.json`).
- **Branch coverage (`llvm-cov --branch`) & mutation testing (`cargo-mutants`):** Run weekly in
  `test-strength-weekly.yml` across recovery, durability, storage, and spill crates to measure
  branch coverage and verify that tests actually fail when production conditions/operators are
  mutated (catching weak assertions and dead test paths).

## 4. Everyday Commands

```bash
# Fast iteration on one crate (set RUSTFLAGS below to reuse check-closeout.py's mold cache)
cargo nextest run -p rizzdb-txn --profile ci
cargo clippy -p rizzdb-txn --all-targets
cargo xtask check-disallowed                         # source, ref, dependency, and user-doc lints
cargo xtask count-lines                              # production/support/test line counts
cargo xtask health                                   # structural subsystem telemetry

# Local pre-push gate (1:1 parity with push ci.yml)
scripts/setup-devbox.py --check || scripts/setup-devbox.py --with-cache  # PG 19 + Python clients + CI-warmed Cargo cache (`scripts/devbox-cache.py restore` for cache only)
scripts/check-closeout.py --pre-push && git push origin HEAD:main        # split cold builds with --build-only / --no-build

# Deeper local verification
scripts/check-closeout.py --pre-nightly              # slow tier + column fast + lsm-tiny smoke + drift_oracle + alloc_telemetry (release-checked)
scripts/check-closeout.py --differentials            # release [profile.differentials] oracles
scripts/check-closeout.py                            # full local matrix (loom, shuttle, doctests)
scripts/check-scripts.py                             # required when scripts/ changes
gh workflow run nightly.yml                          # hosted full Linux verification matrix
```

Other targeted suites:
- Frontend (`web/`): `(cd web && npm run check)`
- Full ORM / PG / black-box / fuzz / crash checks: `scripts/verify-orm-compat.py --server-bin target/debug/rizzdb-server --require-all`, `scripts/verify-pg-compat.py`, `scripts/verify-blackbox.py --server-bin target/debug/rizzdb-server`, `scripts/fuzz-smoke.py`, `scripts/real-fs-crash.py`.
- Performance A/B (same host): `scripts/bench-smoke.py` (release A/B on `oltp-embedded`, `fts-probe`, `eshop-analytics`, `items`).
- Replay an oracle across commits: `scripts/oracle-at.py resource <fix>^ <fix> --seeds 2`.

## 5. Reproducing Failures

```bash
# Exact randomized seed (overrides RIZZDB_SEED_CAP)
RIZZDB_SEED=<seed> cargo nextest run <test_name>

# Storage mode / aggressive flushing / release-checked
RIZZDB_STORAGE=column RIZZDB_LSM_TINY=1 cargo nextest run --cargo-profile release-checked <test_name>

# Memory drift / CountingAlloc calibration
cargo nextest run -p rizzdb-bench --test drift_oracle --cargo-profile release-checked
cargo nextest run -p rizzdb-server --test alloc_telemetry --profile ci

# Loom / Shuttle concurrency models
RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p <crate> --release --lib loom_<test>
RIZZDB_SEED=<seed> RUSTFLAGS="--cfg shuttle" CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib <test>
```

Set `CARGO_PROFILE_DEV_DEBUG=line-tables-only` (or `2`) when attaching a debugger (`[profile.dev]`
defaults to `debug = 0` for fast incremental builds).

## 6. Checklist When Adding Tests

1. **Pick the cheapest tier with real signal:** deterministic unit / `tests/fast/` / `tests/suite/`
   stay under 1 s (`[profile.ci]` kills at 5 s); multi-storage sweeps go in `tests/diff/`;
   exhaustive crash/stress loops go in `tests/slow/`.
2. **Use existing grouped binaries** (`tests/{fast,suite,diff,slow}/main.rs`) to avoid extra link
   overhead; keep standalone top-level `tests/*.rs` binaries only for `#[global_allocator]` memory
   bounds. Prefer `tests/fast/` over `src/` for black-box tests.
3. **Use `SimVfs`, `SimClock`, and `rizzdb_seed`** (`for_each_seed`, `history_seeds`,
   `proptest_config`) instead of real disks or sleeps; never assert on wall-clock sleeps (poll an
   observable condition under a generous deadline).
4. **Use `shuttle` for engine concurrency** and `loom` (with `rizzdb_log::testing::LoomVfs`, never
   `SimVfs`) for small lock-free/atomic state machines.
5. **Keep `scripts/tests/` fast and in-process** (call `module.main(argv)` with mocks).
6. **Avoid hardcoded IDs or data-only cache totals:** capture the returned `IndexId` and remember
   that run metadata shares `BlockCache`.
