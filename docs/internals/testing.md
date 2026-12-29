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
   NoREC/TLP/DQE), and against live PostgreSQL 19 and real ORMs.
3. **Tiered CI:** Fast push CI (`ci.yml`) runs in `dev` (`debug = 0`) with bounded seeds and
   `5 s` timeouts; heavy sweeps, sanitizers, real-FS crashes, fuzzing, and full PG/ORM matrices
   run daily/weekly.
4. **Strict feature isolation:** Fault hooks and storage overrides (`RIZZDB_STORAGE`,
   `RIZZDB_LSM_TINY`) stay behind `testing` / `verify` features so production binaries never
   compile test hooks.

## 2. Testing Tiers & CI Cadence

| Tier | Where & When | Profile & Bounds | Scope |
| --- | --- | --- | --- |
| **Local fast** | `cargo nextest run -p <crate> --profile ci` | `dev`, `5 s` timeout | Unit tests (`src/`), `tests/fast/`, `tests/suite/`, `clippy`, `xtask`. |
| **Push gate** | Every push (`ci.yml`, `records.yml`, `scripts.yml`; local: `check-closeout.py --pre-push`) | `dev`, `PROPTEST_CASES=32`, `RIZZDB_SEED_CAP=1`, `5 s` timeout | `fmt`, `clippy`, `xtask check-disallowed`, `xtask health --check`, `cargo doc`, `records.py check`, fast/suite/SLT, calibration & `alloc_telemetry`, `slab_cache_bench`, `oom_drift_oracle`, `shuttle_`, `--cfg loom` check, live PG 19 + ORM smoke (`compat-smoke.py`). |
| **Pre-nightly & diffs** | Local (`--pre-nightly`, `--differentials`) & daily `nightly.yml` | `release-checked` & `[profile.differentials]`, uncapped seeds | `tests/slow/`, `tests/diff/`, `RIZZDB_STORAGE=column`, `RIZZDB_LSM_TINY=1`, `drift_oracle`, `oom_drift_oracle`, `resource-cap` hostile SQL oracle. |
| **Daily deep** | Scheduled daily (`nightly.yml`) | `release` / `release-checked`, uncapped seeds | Full matrix, `loom_`, `shuttle_`, `cargo-kani` CBMC proofs, `ltm-oracle`, `fuzz-smoke.py`, 1M-op `sim`, `real-fs-crash.py` (`SIGKILL` + `LazyFS`), `ASan`/`LSan`, `TSan`, `Miri`, full PG 19 (`verify-pg-compat.py`), `verify-blackbox.py`, drivers & ORMs. |
| **Weekly & on-demand** | Weekly (`sim-weekly.yml`, `fuzz-weekly.yml`, `macos-smoke.yml`); manual (`test-strength-weekly.yml`) | Rotating non-overlapping seed windows | `>= 10M`-op `sim` + 300-run `crash-campaign`, sharded deep `cargo-fuzz`, macOS/BSD POSIX smoke; on-demand `llvm-cov --branch` & `cargo-mutants`. |

## 3. Tools & Oracles Explained

### Durability, Simulation & Crash Recovery
- **`SimVfs` & `SimClock` (`rizzdb-log`):** In-memory VFS and deterministic clock injecting torn
  writes, dropped unsynced writes, `ENOSPC`, `EIO`, `IoBatch` short-read/cancel/retry faults, and
  crash-at-every-operation faults.
- **Whole-engine `sim` & `crash-campaign` (`rizzdb-experiment`, `scripts/crash-campaign.py`):**
  Drives randomized multi-client DDL/DML, checkpoints, compactions, and crashes against the
  in-memory reference model (`tests/model`) to prove zero lost committed writes (`1M` ops daily,
  `10M` ops + 300-run multi-storage crash campaign weekly).
- **`real-fs-crash.py` (`SIGKILL` + `LazyFS`):** Complements `SimVfs` on real Linux syscalls:
  sends `SIGKILL` to `rizzdb-server` over **LazyFS** (a FUSE filesystem that drops un-`fsync`ed
  page-cache writes on crash) to catch missing `fsync`/dir-sync bugs.
- **`verify_scrub` & `hostile_env`:** Exercises online/offline `VERIFY` under bit-rot, truncated
  files, `EMFILE`, and `ENOSPC` so corruption is caught without misclassifying transient I/O errors.

### Concurrency, Formal Verification & Memory Safety
- **`Loom` (`--cfg loom`):** Exhaustive atomic memory-ordering model checker for small lock-free
  state machines (`MemoryManager`, locks, commit flags; uses `LoomVfs`, never `SimVfs`).
- **`Shuttle` + `SimExecutor` (`--cfg shuttle`):** Randomized PCT scheduler scaling to full
  multi-threaded `EngineInner` transactions over `SimVfs` to catch races, livelocks, and deadlocks.
- **`cargo-kani` (`#[cfg(kani)]`, CBMC):** Bit-precise bounded model checking directly over
  production kernels (`rizzdb-wire` binary/filter/Roaring decoders & MVCC retention, `rizzdb-core`
  `Value`/`ArrayVal` `Eq`/`Ord`/`Hash` axioms, order-preserving key codecs / `Key::succ` /
  `KeyRange` / temporal / PG OID invariants, `TrackedVec` reclaim & `SpeculativeGuard`,
  unbounded `ArbitratorAccounting` conservation induction & `SlabSlotBitmap` pin/slot invariants,
  `rizzdb-lsm` column bit-packing, `Zone::may_match`, `ForHdr`, `Delta2`/`FloatXor`, and safe-Rust
  LZ4 decompression, `rizzdb-index` FTS WAND `u64::MAX`/BM25 monotonicity, `rizzdb-exec`
  window/LAG/LEAD/PreAggJoin boundary math, `rizzdb-query` 4-state `GucStack`, `rizzdb-log`
  manifest edit/format gates, and `rizzdb-server` PG v3.0 wire readers & SCRAM/DER OID parsers;
  `ADR-0118`, `ADR-0121`, `ADR-0122`).
- **`ASan` / `LSan` / `TSan` & `Miri`:** Nightly sanitizers for bounds/leak/race detection, plus
  `Miri` abstract-machine UB/aliasing checks over low-level allocator code (`memory/alloc.rs`).

### SQL & Transaction Correctness
- **Multi-storage & reference differentials (`tests/model`, `RIZZDB_STORAGE=column`,
  `RIZZDB_LSM_TINY=1`):** Compares `Row`, `Column`, and `ScanOnly` against the reference model;
  `RIZZDB_LSM_TINY=1` forces tiny runs so flush/compaction bugs trigger on small inputs.
- **`SLT` (`rizzdb-query/tests/slt/`) & `pg_regress` (`verify-pg-compat.py`):** Curated SQL and
  PostgreSQL 19 conformance suites (types, casts, NULL/3VL, joins, aggregates, windows, CTEs, DDL).
- **`sql_oracle_harness` (`tests/diff/sql_oracle.rs`):** Seed-driven differential sweeps across
  storage layouts, checkpoints, `ALTER TABLE`, indexes, compaction, and adversarial SQL.
- **SQLancer & 4-way SQLsmith (`scripts/sqlancer_oracles.py`):** Generative oracles against live PG 19 —
  *NoREC* (optimized vs. full-scan rewrite), *TLP* (`p` / `NOT p` / `IS NULL` partition union),
  *DQE* (`SELECT`/`UPDATE`/`DELETE` predicate parity), and *4-way compositional SQLsmith* across all
  PG types (`ARRAY`, `DECIMAL`, `TIMESTAMPTZ`, `JSON`, `BYTEA`, `DOUBLE PRECISION` `NaN`/`-0.0`/`±Inf`,
  `i64::MIN`/`MAX`, `NULL`-heavy, and empty tables) plus DML + `SAVEPOINT` comparing (1) optimized
  indexed plans, (2) unoptimized/no-index/materialized-barrier plans, (3) tight-memory forced spill,
  and (4) live PG 19 over `pgwire`.
- **Hermitage / Elle & `pg_isolation`:** Verifies MVCC Snapshot Isolation anomalies and concurrent
  DDL/DML schedules against PostgreSQL semantics.
- **Drivers & ORMs (`test-pg-drivers.py`, `verify-orm-compat.py`, `verify-blackbox.py`):** End-to-end
  `pgwire`, SCRAM-SHA-256, TLS, `COPY`, and real clients (`psql`, `psycopg`, `sqlx`, SQLAlchemy,
  Drizzle) plus black-box fault handling.

### Memory, Spill, Failpoints & Resource Bounds
- **`CountingAlloc`, `MemoryDriftTracker` & `QueryAllocScope` (`rizzdb-core`):** Exact live/peak
  heap accounting with deterministic one-shot hard caps (`set_cap`), fail-at-*k*-th-alloc
  (`set_fail_after`), lock-free `allocated - reserved` drift watermarks (`MemoryDriftTracker`), and
  per-query telemetry (`alloc_telemetry`).
- **Drift, OOM & calibration oracles (`drift_oracle`, `oom_drift_oracle`, `slab_cache_bench`,
  `roaring_calibration`, `tls_calibration`):** `drift_oracle` runs `O(N)` workloads at `N` and `4N`
  across every `DataType`, SQL operators (`FTS WAND`, `ARRAY` functions, `TopN`, `PreAggJoin`,
  spilled `Window`), and maintenance/wire paths (`COPY`, `VERIFY`, `CREATE [UNIQUE/FTS/BITMAP/JSON]
  INDEX`, `SAVEPOINT`) under `CountingAlloc` (`delta_tracked >= 0.75 * delta_actual`, zero
  post-drop leaks); `oom_drift_oracle` exercises fail-at-*k* OS OOM, `RetryAfterReclaiming`, Row +
  Column spill/DML/OOM, and real TCP `pgwire` SQLSTATE `53200` + `/metrics`
  `rizzdb_memory_untracked_bytes` bounds; `slab_cache_bench` verifies `SizeClassSlabCache` churn,
  phase-shift cap compliance, pin-stress P99, and `IoBatch` multi-file throughput; calibration
  suites bound wrapped third-party crates (`roaring`, `rustls`).
- **`OnIndex(k)` OOM & Cancel failpoints (`on_index_failpoints`, `on_index_pgwire`):** Deterministic
  step-by-step countdown failpoints on `MemoryManager` reservations and `Resources`/`Verify` cancel
  checks sweeping `k = 1..N` across `Spill`, `PreAggJoin`, `Window`, `CREATE INDEX`, `VERIFY`,
  `COPY`, and `SAVEPOINT` (verifying zero panics, zero leaked reservations, bounded cancel latency,
  and strict `VERIFY` error classification).
- **`spill_oracle_harness`, `ltm-oracle` & `resource-cap`:** Verify spilled execution matches
  in-memory results with zero leaked reservations (including larger-than-memory datasets in
  `ltm-oracle`) and keep hostile SQL within RAM/time ceilings.

### Fuzzing, Static Guardrails & Test Strength
- **`cargo-fuzz` (`fuzz/`, `fuzz-smoke.py`, `fuzz-weekly.yml`):** Coverage-guided libFuzzer
  targets with committed corpora across SQL, `pgwire`, `core` parsers, WAL, manifest, `.run`,
  `.seg`, `.blb`, and spill formats, paired with an automated `llvm-cov` coverage gate
  (`fuzz-smoke.py --check-coverage`) verifying corpora penetrate past header/CRC gates into payload
  decoding.
- **Static guardrails (`cargo xtask check-disallowed`, `cargo xtask health --check`):** AST/token
  push gates enforcing `unsafe` confinement, deterministic seams, `ADR-0113` memory rules, crate
  dependency direction, and structural health ratchets.
- **On-demand test strength (`test-strength-weekly.yml`):** Manual `workflow_dispatch` workflow
  for branch coverage (`llvm-cov --branch`) and mutation testing (`cargo-mutants`).

## 4. Everyday Commands & Reproduction

```bash
# Fast iteration on one crate
cargo nextest run -p rizzdb-txn --profile ci
cargo clippy -p rizzdb-txn --all-targets
cargo xtask check-disallowed && cargo xtask health --check

# Local pre-push gate (1:1 with push ci.yml; `--changed [--since REF]` scopes to affected crates/smokes; split cold builds with --build-only / --no-build)
scripts/setup-devbox.py --check || scripts/setup-devbox.py --with-cache
scripts/check-closeout.py --pre-push --changed && git push origin HEAD:main
scripts/check-closeout.py --pre-push && git push origin HEAD:main

# Deeper local / hosted verification
scripts/check-closeout.py --pre-nightly       # slow + column fast + lsm-tiny + drift_oracle + alloc_telemetry
scripts/check-closeout.py --differentials     # release [profile.differentials] oracles
scripts/check-closeout.py                     # full local matrix (loom, shuttle, doctests)
scripts/check-scripts.py                      # required when scripts/ changes
gh workflow run nightly.yml                   # hosted full Linux verification matrix

# Offline CBMC formal verification (install once: `cargo install --locked kani-verifier --version 0.69.0 && cargo kani setup`)
scripts/check-kani.py --timeout 300             # all Kani crates with process-group cleanup
scripts/check-kani.py --crates rizzdb-core,rizzdb-lsm,rizzdb-server

# Reproducing failures (exact seed, storage/flush mode, memory, concurrency)
RIZZDB_SEED=<seed> cargo nextest run <test_name>
RIZZDB_STORAGE=column RIZZDB_LSM_TINY=1 cargo nextest run --cargo-profile release-checked <test_name>
cargo nextest run -p rizzdb-bench --test drift_oracle --cargo-profile release-checked
RUSTFLAGS="--cfg loom -D warnings" CARGO_TARGET_DIR=target/loom cargo test -p <crate> --release --lib loom_<test>
RIZZDB_SEED=<seed> RUSTFLAGS="--cfg shuttle" CARGO_TARGET_DIR=target/shuttle cargo test -p rizzdb-txn --release --lib <test>
```

Set `CARGO_PROFILE_DEV_DEBUG=line-tables-only` (or `2`) when attaching a debugger (`[profile.dev]`
defaults to `debug = 0`). Targeted scripts: `(cd web && npm run check)`, `scripts/verify-pg-compat.py`,
`scripts/verify-orm-compat.py`, `scripts/verify-blackbox.py`, `scripts/fuzz-smoke.py`,
`scripts/real-fs-crash.py`, `scripts/bench-smoke.py`, `scripts/oracle-at.py`.

## 5. Checklist When Adding Tests

1. **Pick the cheapest tier with real signal:** unit / `tests/fast/` / `tests/suite/` under `1 s`
   (`5 s` CI kill); multi-storage sweeps in `tests/diff/`; heavy crash/stress loops in `tests/slow/`.
2. **Use grouped binaries** (`tests/{fast,suite,diff,slow}/main.rs`) to avoid link overhead; reserve
   standalone `tests/*.rs` binaries for `#[global_allocator]` bounds. Prefer `tests/fast/` over
   `src/` for black-box tests.
3. **Use `SimVfs`, `SimClock`, and `rizzdb_seed`** (`for_each_seed`, `history_seeds`,
   `proptest_config`) — never wall-clock sleeps.
4. **Use `shuttle` for engine concurrency** and `loom` (with `LoomVfs`, never `SimVfs`) for small
   lock-free state machines.
5. **Keep `scripts/tests/` fast and in-process** (call `module.main(argv)` with mocks).
6. **Keep push-CI and `--pre-nightly` `nextest` steps unified under `--workspace`:** filter with
   `-E 'package(...) & ...'` instead of `-p <crate>` (which drops `rizzdb-server`'s `rustix`
   features and forces Cargo to recompile workspace crates), and keep any new no-dev binary inside
   the single `build runtime bins` step (enforced by `scripts/tests/check_closeout_test.py`).
